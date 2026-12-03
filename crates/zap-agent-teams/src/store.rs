//! `zap-agent-teams` SQLite WAL 持久化存储、CAS 并发门禁、attempt_id 栅栏与进程重启孤儿自愈。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use rusqlite::{params, Connection, OptionalExtension};

#[cfg(test)]
use super::schema::init_schema;
use super::schema::open_connection;
use super::types::{
    clean_path_str, compute_and_assign_waves, domain_badge_cn, elapsed_secs_between,
    merge_bound_projects, new_team_id, normalize_domain, now_ts, truncate_chars_safe,
    PlanClarificationItem, RoleBindingPreset, TeamContract, TeamEvent, TeamGlobalConfig, TeamImage,
    TeamProjectPreset, TeamRound, TeamRoundTaskSnapshot, TeamRun, TeamRunDetail, TeamTask,
    HARD_CAP_MAX_REPAIRS, MAX_CONTRACT_CHARS, MAX_DELIVERED_SQL_CHARS, MAX_EXCERPT_CHARS,
};

pub(crate) struct TeamStoreInner {
    #[allow(dead_code)]
    pub(crate) data_dir: PathBuf,
    pub(crate) conn: Connection,
}

static TEAM_STORE: OnceLock<Mutex<Option<TeamStoreInner>>> = OnceLock::new();

pub(crate) fn default_data_dir() -> PathBuf {
    #[cfg(test)]
    {
        static TEST_DIR: OnceLock<PathBuf> = OnceLock::new();
        return TEST_DIR
            .get_or_init(|| {
                let d = std::env::temp_dir()
                    .join(format!("zap-agent-teams-test-{}", std::process::id()));
                let _ = std::fs::create_dir_all(&d);
                d
            })
            .clone();
    }
    #[cfg(not(test))]
    {
        if let Ok(custom) = std::env::var("ZAP_AGENT_TEAMS_DIR") {
            let trimmed = custom.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed);
            }
        }
        zap_config::Config::config_dir().join("agent-teams")
    }
}

pub(crate) fn with_team_store<F, R>(f: F) -> Result<R, String>
where
    F: FnOnce(&mut TeamStoreInner) -> Result<R, String>,
{
    let lock = TEAM_STORE.get_or_init(|| Mutex::new(None));
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        let dir = default_data_dir();
        let conn = open_connection(&dir)?;
        reconcile_interrupted_runs_on_boot(&conn);
        *guard = Some(TeamStoreInner {
            data_dir: dir,
            conn,
        });
    }
    let inner = guard.as_mut().expect("team store initialized");
    f(inner)
}

#[cfg(test)]
pub(crate) fn setup_mem_team_db() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    init_schema(&conn).unwrap();
    conn
}

/// 进程启动孤儿自愈：上次宿主退出时若仍有 `running` 态任务单，平滑收敛为 `paused`，允许用户一键续跑或重新生成设计。
fn reconcile_interrupted_runs_on_boot(conn: &Connection) {
    let now = now_ts();
    let mut stmt = match conn.prepare("SELECT id, stage FROM team_runs WHERE status = 'running'") {
        Ok(s) => s,
        Err(_) => return,
    };
    let rows: Vec<(String, String)> = match stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?))) {
        Ok(rows) => rows.flatten().collect(),
        Err(_) => Vec::new(),
    };
    for (run_id, stage) in rows {
        let next_status = if matches!(stage.as_str(), "planning" | "sql_designing") {
            "paused"
        } else {
            "paused"
        };
        let _ = conn.execute(
            "UPDATE team_runs SET status = ?1, revision = revision + 1, updated_at = ?2 WHERE id = ?3",
            params![next_status, now, run_id],
        );
        settle_running_tasks_duration_for_run_conn(conn, &run_id, &now);
        let _ = conn.execute(
            "UPDATE team_tasks
             SET status = 'ready', attempt_id = '', active_started_at = '', updated_at = ?1
             WHERE run_id = ?2 AND status IN ('running', 'verifying', 'repairing')",
            params![now, run_id],
        );
        let _ = append_event_conn(
            conn,
            &run_id,
            "run_paused_recovery",
            "",
            "system",
            "检测到宿主重启，已自动保护现场并暂停当前任务，点击继续即可无缝恢复。",
            "",
        );
    }
}

// ---------------------------------------------------------------------------
// Global Config & Role Binding Presets
// ---------------------------------------------------------------------------

pub(crate) fn load_config_conn(conn: &Connection) -> TeamGlobalConfig {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'team_config'",
            [],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten();
    let mut cfg = raw
        .and_then(|s| serde_json::from_str::<TeamGlobalConfig>(&s).ok())
        .unwrap_or_default();
    cfg.max_repairs = cfg.max_repairs.min(HARD_CAP_MAX_REPAIRS);
    cfg.max_parallel_per_wave = cfg.max_parallel_per_wave.clamp(1, 6);
    if cfg.default_lead_agent_id.trim().is_empty() {
        cfg.default_lead_agent_id = "none".to_string();
    } else {
        cfg.default_lead_agent_id = cfg.default_lead_agent_id.trim().to_string();
    }
    cfg
}

pub(crate) fn save_config_conn(conn: &Connection, cfg: &TeamGlobalConfig) -> Result<(), String> {
    let mut sanitized = cfg.clone();
    sanitized.max_repairs = sanitized.max_repairs.min(HARD_CAP_MAX_REPAIRS);
    sanitized.max_parallel_per_wave = sanitized.max_parallel_per_wave.clamp(1, 6);
    if sanitized.default_lead_agent_id.trim().is_empty() {
        sanitized.default_lead_agent_id = "none".to_string();
    } else {
        sanitized.default_lead_agent_id = sanitized.default_lead_agent_id.trim().to_string();
    }
    sanitized
        .prompt_templates
        .retain(|k, v| !k.trim().is_empty() && !v.trim().is_empty());
    let raw = serde_json::to_string(&sanitized).map_err(|e| e.to_string())?;
    conn.execute(
        "INSERT INTO meta (key, value) VALUES ('team_config', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![raw],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub(crate) fn load_role_presets_conn(conn: &Connection) -> Result<Vec<RoleBindingPreset>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT domain, working_dir, agent_id, model, updated_at
             FROM role_presets
             ORDER BY domain ASC",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |r| {
            let wd: String = r.get(1)?;
            Ok(RoleBindingPreset {
                domain: r.get(0)?,
                working_dir: clean_path_str(&wd),
                agent_id: r.get(2)?,
                model: r.get(3)?,
                updated_at: r.get(4)?,
            })
        })
        .map_err(|e| e.to_string())?;
    Ok(rows.flatten().collect())
}

pub(crate) fn delete_role_preset_conn(conn: &Connection, domain: &str) -> Result<(), String> {
    let norm = normalize_domain(domain);
    conn.execute("DELETE FROM role_presets WHERE domain = ?1", params![norm])
        .map_err(|e| e.to_string())?;
    Ok(())
}

pub(crate) fn upsert_role_preset_conn(
    conn: &Connection,
    preset: &RoleBindingPreset,
) -> Result<(), String> {
    let domain = normalize_domain(&preset.domain);
    let now = now_ts();
    let clean_wd = clean_path_str(&preset.working_dir);
    conn.execute(
        "INSERT INTO role_presets (domain, working_dir, agent_id, model, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(domain) DO UPDATE SET
             working_dir = excluded.working_dir,
             agent_id = excluded.agent_id,
             model = excluded.model,
             updated_at = excluded.updated_at",
        params![
            domain,
            clean_wd,
            if preset.agent_id.trim().is_empty() {
                "none"
            } else {
                preset.agent_id.trim()
            },
            preset.model.trim(),
            now
        ],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub(crate) fn load_custom_projects_conn(
    conn: &Connection,
) -> Result<Vec<TeamProjectPreset>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, name, domain, working_dir, agent_id, avatar_id, model, notes, sort_order, updated_at
             FROM team_projects
             ORDER BY sort_order ASC, updated_at DESC",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |r| {
            let sort_i64: i64 = r.get(8)?;
            Ok(TeamProjectPreset {
                id: r.get(0)?,
                name: r.get(1)?,
                domain: r.get(2)?,
                working_dir: r.get(3)?,
                agent_id: r.get(4)?,
                avatar_id: r.get(5)?,
                model: r.get(6)?,
                notes: r.get(7)?,
                sort_order: usize::try_from(sort_i64.max(0)).unwrap_or(0),
                updated_at: r.get(9)?,
            })
        })
        .map_err(|e| e.to_string())?;
    Ok(rows.flatten().collect())
}

pub(crate) fn upsert_custom_project_conn(
    conn: &Connection,
    proj: &TeamProjectPreset,
) -> Result<TeamProjectPreset, String> {
    let clean_name = proj.name.trim();
    if clean_name.is_empty() {
        return Err("请输入项目名称".to_string());
    }
    let id = if proj.id.trim().is_empty() {
        new_team_id("prj")
    } else {
        proj.id.trim().to_string()
    };
    let domain = normalize_domain(&proj.domain);
    let working_dir = clean_path_str(&proj.working_dir);
    let agent_id = if proj.agent_id.trim().is_empty() {
        "none".to_string()
    } else {
        proj.agent_id.trim().to_string()
    };
    let avatar_id = proj.avatar_id.trim().to_string();
    let model = proj.model.trim().to_string();
    let notes = proj.notes.trim().to_string();
    let now = now_ts();
    let sort_order = proj.sort_order;

    conn.execute(
        "INSERT INTO team_projects (
            id, name, domain, working_dir, agent_id, avatar_id, model, notes, sort_order, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT(id) DO UPDATE SET
            name = excluded.name,
            domain = excluded.domain,
            working_dir = excluded.working_dir,
            agent_id = excluded.agent_id,
            avatar_id = excluded.avatar_id,
            model = excluded.model,
            notes = excluded.notes,
            sort_order = excluded.sort_order,
            updated_at = excluded.updated_at",
        params![
            id,
            clean_name,
            domain,
            working_dir,
            agent_id,
            avatar_id,
            model,
            notes,
            sort_order as i64,
            now
        ],
    )
    .map_err(|e| e.to_string())?;

    Ok(TeamProjectPreset {
        id,
        name: clean_name.to_string(),
        domain,
        working_dir,
        agent_id,
        avatar_id,
        model,
        notes,
        sort_order,
        updated_at: now,
    })
}

pub(crate) fn delete_custom_project_conn(conn: &Connection, id: &str) -> Result<(), String> {
    conn.execute(
        "DELETE FROM team_projects WHERE id = ?1",
        params![id.trim()],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Runs, Tasks, Contracts & Events CRUD + CAS / Fencing Primitives
// ---------------------------------------------------------------------------

fn row_to_run(r: &rusqlite::Row<'_>) -> rusqlite::Result<TeamRun> {
    let rev: i64 = r.get(5)?;
    let auto_verify: i64 = r.get(6)?;
    let max_repairs: i64 = r.get(7)?;
    let requires_db_i64: i64 = r.get(15)?;
    let images_json: String = r.get(20)?;
    let goal_images: Vec<TeamImage> = serde_json::from_str(&images_json).unwrap_or_default();
    let sql_wd_raw: String = r.get(21)?;
    let overrides_json: String = r.get(25)?;
    let prompt_overrides: BTreeMap<String, String> =
        serde_json::from_str(&overrides_json).unwrap_or_default();
    let round_no_i64: i64 = r.get(26)?;
    let lead_agent_raw: String = r.get(27)?;
    let clarifications_json: String = r.get(28).unwrap_or_else(|_| "[]".to_string());
    let clarifications: Vec<PlanClarificationItem> =
        serde_json::from_str(&clarifications_json).unwrap_or_default();
    let bound_projects_json: String = r.get(29).unwrap_or_else(|_| "[]".to_string());
    let bound_projects: Vec<TeamProjectPreset> =
        serde_json::from_str(&bound_projects_json).unwrap_or_default();
    let lead_session_id: String = r.get(30).unwrap_or_default();
    let lead_agent_id = if lead_agent_raw.trim().is_empty() {
        "none".to_string()
    } else {
        lead_agent_raw.trim().to_string()
    };
    Ok(TeamRun {
        id: r.get(0)?,
        title: r.get(1)?,
        user_goal: r.get(2)?,
        mode: r.get(3)?,
        status: r.get(4)?,
        stage: r.get(14)?,
        requires_db: requires_db_i64 != 0,
        execution_plan: r.get(16)?,
        clarifications,
        sql_schema_draft: r.get(17)?,
        interface_spec: r.get(18)?,
        delivery_sql: r.get(19)?,
        sql_working_dir: clean_path_str(&sql_wd_raw),
        sql_agent_id: r.get(22)?,
        sql_model: r.get(23)?,
        sql_session_id: r.get(24)?,
        prompt_overrides,
        goal_images,
        bound_projects,
        revision: u64::try_from(rev.max(0)).unwrap_or(1),
        auto_verify: auto_verify != 0,
        max_repairs: u32::try_from(max_repairs.max(0))
            .unwrap_or(2)
            .min(HARD_CAP_MAX_REPAIRS),
        lead_model: r.get(8)?,
        lead_agent_id,
        lead_session_id,
        current_round_no: u32::try_from(round_no_i64.max(1)).unwrap_or(1),
        source_triage_id: r.get(9)?,
        synthesis_report: r.get(10)?,
        created_at: r.get(11)?,
        updated_at: r.get(12)?,
        finished_at: r.get(13)?,
    })
}

fn row_to_task(r: &rusqlite::Row<'_>) -> rusqlite::Result<TeamTask> {
    let deps_json: String = r.get(6)?;
    let wave_i64: i64 = r.get(7)?;
    let sort_i64: i64 = r.get(8)?;
    let attempt_i64: i64 = r.get(15)?;
    let repair_i64: i64 = r.get(17)?;
    let files_json: String = r.get(22)?;
    let images_json: String = r.get(31)?;
    let round_files_json: String = r.get(33)?;
    let round_duration_i64: i64 = r.get(36).unwrap_or(0);
    Ok(TeamTask {
        id: r.get(0)?,
        run_id: r.get(1)?,
        domain: r.get(2)?,
        title: r.get(3)?,
        description: r.get(4)?,
        acceptance_criteria: r.get(5)?,
        depends_on: serde_json::from_str(&deps_json).unwrap_or_default(),
        wave: usize::try_from(wave_i64.max(1)).unwrap_or(1),
        sort_order: usize::try_from(sort_i64.max(0)).unwrap_or(0),
        project_slot_id: r.get(27)?,
        project_name: r.get(28)?,
        avatar_id: r.get(29)?,
        working_dir: r.get(9)?,
        project_hash: r.get(10)?,
        agent_id: r.get(11)?,
        agent_label: r.get(12)?,
        model: r.get(13)?,
        session_id: r.get(14)?,
        custom_prompt: r.get(30)?,
        images: serde_json::from_str(&images_json).unwrap_or_default(),
        revision_note: r.get(32)?,
        status: r.get(23)?,
        attempt: u32::try_from(attempt_i64.max(0)).unwrap_or(0),
        attempt_id: r.get(16)?,
        repair_count: u32::try_from(repair_i64.max(0)).unwrap_or(0),
        contract_summary: r.get(18)?,
        last_output_excerpt: r.get(19)?,
        verify_verdict: r.get(20)?,
        verify_feedback: r.get(21)?,
        touched_files: serde_json::from_str(&files_json).unwrap_or_default(),
        round_touched_files: serde_json::from_str(&round_files_json).unwrap_or_default(),
        delivered_sql: r.get(34)?,
        rework_sql: r.get(35).unwrap_or_default(),
        round_duration_secs: u64::try_from(round_duration_i64.max(0)).unwrap_or(0),
        active_started_at: r.get(37).unwrap_or_default(),
        started_at: r.get(24)?,
        updated_at: r.get(25)?,
        finished_at: r.get(26)?,
    })
}

pub(crate) fn list_runs_conn(conn: &Connection, limit: usize) -> Result<Vec<TeamRun>, String> {
    let lim = limit.clamp(1, 200) as i64;
    let mut stmt = conn
        .prepare(
            "SELECT id, title, user_goal, mode, status, revision, auto_verify, max_repairs,
                    lead_model, source_triage_id, synthesis_report, created_at, updated_at, finished_at,
                    stage, requires_db, execution_plan, sql_schema_draft, interface_spec, delivery_sql, goal_images_json,
                    sql_working_dir, sql_agent_id, sql_model, sql_session_id, prompt_overrides_json,
                    current_round_no, lead_agent_id, clarifications_json, bound_projects_json, lead_session_id
             FROM team_runs
             ORDER BY updated_at DESC
             LIMIT ?1",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![lim], row_to_run)
        .map_err(|e| e.to_string())?;
    Ok(rows.flatten().collect())
}

pub(crate) fn load_run_conn(conn: &Connection, run_id: &str) -> Result<Option<TeamRun>, String> {
    conn.query_row(
        "SELECT id, title, user_goal, mode, status, revision, auto_verify, max_repairs,
                lead_model, source_triage_id, synthesis_report, created_at, updated_at, finished_at,
                stage, requires_db, execution_plan, sql_schema_draft, interface_spec, delivery_sql, goal_images_json,
                sql_working_dir, sql_agent_id, sql_model, sql_session_id, prompt_overrides_json,
                current_round_no, lead_agent_id, clarifications_json, bound_projects_json, lead_session_id
         FROM team_runs
         WHERE id = ?1",
        params![run_id],
        row_to_run,
    )
    .optional()
    .map_err(|e| e.to_string())
}

pub(crate) fn load_tasks_for_run_conn(
    conn: &Connection,
    run_id: &str,
) -> Result<Vec<TeamTask>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, run_id, domain, title, description, acceptance_criteria,
                    depends_on_json, wave, sort_order, working_dir, project_hash,
                    agent_id, agent_label, model, session_id, attempt, attempt_id,
                    repair_count, contract_summary, last_output_excerpt, verify_verdict,
                    verify_feedback, touched_files_json, status, started_at, updated_at, finished_at,
                    project_slot_id, project_name, avatar_id, custom_prompt, images_json, revision_note,
                    round_touched_files_json, delivered_sql, rework_sql, round_duration_secs, active_started_at
             FROM team_tasks
             WHERE run_id = ?1
             ORDER BY wave ASC, sort_order ASC",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![run_id], row_to_task)
        .map_err(|e| e.to_string())?;
    Ok(rows.flatten().collect())
}

pub(crate) fn load_task_conn(conn: &Connection, task_id: &str) -> Result<Option<TeamTask>, String> {
    conn.query_row(
        "SELECT id, run_id, domain, title, description, acceptance_criteria,
                depends_on_json, wave, sort_order, working_dir, project_hash,
                agent_id, agent_label, model, session_id, attempt, attempt_id,
                repair_count, contract_summary, last_output_excerpt, verify_verdict,
                verify_feedback, touched_files_json, status, started_at, updated_at, finished_at,
                project_slot_id, project_name, avatar_id, custom_prompt, images_json, revision_note,
                round_touched_files_json, delivered_sql, rework_sql, round_duration_secs, active_started_at
         FROM team_tasks
         WHERE id = ?1",
        params![task_id],
        row_to_task,
    )
    .optional()
    .map_err(|e| e.to_string())
}

pub(crate) fn load_contracts_for_run_conn(
    conn: &Connection,
    run_id: &str,
) -> Result<Vec<TeamContract>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, run_id, from_task_id, domain, title, schema_or_api, notes, created_at
             FROM team_contracts
             WHERE run_id = ?1
             ORDER BY created_at ASC",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![run_id], |r| {
            Ok(TeamContract {
                id: r.get(0)?,
                run_id: r.get(1)?,
                from_task_id: r.get(2)?,
                domain: r.get(3)?,
                title: r.get(4)?,
                schema_or_api: r.get(5)?,
                notes: r.get(6)?,
                created_at: r.get(7)?,
            })
        })
        .map_err(|e| e.to_string())?;
    Ok(rows.flatten().collect())
}

pub(crate) fn load_task_statuses_by_run_conn(
    conn: &Connection,
    run_ids: &[String],
) -> Result<std::collections::HashMap<String, Vec<String>>, String> {
    use std::collections::HashMap;
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    if run_ids.is_empty() {
        return Ok(map);
    }
    let placeholders = (1..=run_ids.len())
        .map(|idx| format!("?{idx}"))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT run_id, status
         FROM team_tasks
         WHERE run_id IN ({placeholders})
         ORDER BY wave ASC, sort_order ASC"
    );
    let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
    let params = rusqlite::params_from_iter(run_ids.iter());
    let rows = stmt
        .query_map(params, |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .map_err(|e| e.to_string())?;
    for row in rows.flatten() {
        map.entry(row.0).or_default().push(row.1);
    }
    Ok(map)
}

pub(crate) fn append_task_note_conn(
    conn: &Connection,
    run_id: &str,
    task_id: &str,
    note: &str,
) -> Result<(), String> {
    let now = now_ts();
    let cur = load_task_conn(conn, task_id)?.ok_or_else(|| format!("未找到子任务: {task_id}"))?;
    if cur.run_id != run_id {
        return Err("子任务与当前任务单不匹配".to_string());
    }
    let trimmed = note.trim();
    if trimmed.is_empty() {
        return Err("补充指令不能为空".to_string());
    }
    let next_desc = if cur.description.trim().is_empty() {
        format!("[补充指令 {now}] {trimmed}")
    } else {
        format!("{}\n[补充指令 {now}] {trimmed}", cur.description.trim_end())
    };
    conn.execute(
        "UPDATE team_tasks SET description = ?1, updated_at = ?2 WHERE id = ?3",
        params![next_desc, now, task_id],
    )
    .map_err(|e| e.to_string())?;
    conn.execute(
        "UPDATE team_runs SET revision = revision + 1, updated_at = ?1 WHERE id = ?2",
        params![now, run_id],
    )
    .ok();
    Ok(())
}

pub(crate) fn update_task_followup_result_conn(
    conn: &Connection,
    task_id: &str,
    excerpt: &str,
    touched_files: &[String],
    round_touched_files: &[String],
) -> Result<(), String> {
    let now = now_ts();
    let clean_excerpt = truncate_chars_safe(excerpt, MAX_EXCERPT_CHARS);
    let files_json = serde_json::to_string(touched_files).unwrap_or_else(|_| "[]".into());
    let round_files_json =
        serde_json::to_string(round_touched_files).unwrap_or_else(|_| "[]".into());
    conn.execute(
        "UPDATE team_tasks
         SET last_output_excerpt = ?1, touched_files_json = ?2, round_touched_files_json = ?3, updated_at = ?4
         WHERE id = ?5",
        params![clean_excerpt, files_json, round_files_json, now, task_id],
    )
    .map_err(|e| e.to_string())?;
    if let Ok(Some(t)) = load_task_conn(conn, task_id) {
        let _ = conn.execute(
            "UPDATE team_runs SET revision = revision + 1, updated_at = ?1 WHERE id = ?2",
            params![now, t.run_id],
        );
    }
    Ok(())
}

pub(crate) fn update_task_delivered_sql_conn(
    conn: &Connection,
    task_id: &str,
    sql_script: &str,
) -> Result<(), String> {
    let clean_sql = sql_script.trim_start_matches('\u{feff}').trim();
    if clean_sql.is_empty() {
        return Ok(());
    }
    let bounded = if clean_sql.chars().count() > MAX_DELIVERED_SQL_CHARS {
        clean_sql
            .chars()
            .take(MAX_DELIVERED_SQL_CHARS)
            .collect::<String>()
    } else {
        clean_sql.to_string()
    };
    let now = now_ts();
    conn.execute(
        "UPDATE team_tasks SET delivered_sql = ?1, updated_at = ?2 WHERE id = ?3",
        params![bounded, now, task_id],
    )
    .map_err(|e| e.to_string())?;
    if let Ok(Some(t)) = load_task_conn(conn, task_id) {
        let _ = conn.execute(
            "UPDATE team_runs SET revision = revision + 1, updated_at = ?1 WHERE id = ?2",
            params![now, t.run_id],
        );
    }
    Ok(())
}

pub(crate) fn update_task_rework_sql_conn(
    conn: &Connection,
    task_id: &str,
    rework_sql: &str,
) -> Result<(), String> {
    let clean_sql = rework_sql.trim_start_matches('\u{feff}').trim();
    let bounded = if clean_sql.chars().count() > MAX_DELIVERED_SQL_CHARS {
        clean_sql
            .chars()
            .take(MAX_DELIVERED_SQL_CHARS)
            .collect::<String>()
    } else {
        clean_sql.to_string()
    };
    let now = now_ts();
    conn.execute(
        "UPDATE team_tasks SET rework_sql = ?1, updated_at = ?2 WHERE id = ?3",
        params![bounded, now, task_id],
    )
    .map_err(|e| e.to_string())?;
    if let Ok(Some(t)) = load_task_conn(conn, task_id) {
        let _ = conn.execute(
            "UPDATE team_runs SET revision = revision + 1, updated_at = ?1 WHERE id = ?2",
            params![now, t.run_id],
        );
    }
    Ok(())
}

/// 将指定任务单下所有仍在计时的活跃成员耗时结算到 `round_duration_secs` 并清空 `active_started_at`。
pub(crate) fn settle_running_tasks_duration_for_run_conn(
    conn: &Connection,
    run_id: &str,
    now: &str,
) {
    let Ok(tasks) = load_tasks_for_run_conn(conn, run_id) else {
        return;
    };
    for t in tasks {
        if !matches!(t.status.as_str(), "running" | "verifying" | "repairing") {
            continue;
        }
        let delta = if !t.active_started_at.trim().is_empty() {
            elapsed_secs_between(&t.active_started_at, now)
        } else {
            0
        };
        let next_dur = t.round_duration_secs.saturating_add(delta);
        let _ = conn.execute(
            "UPDATE team_tasks SET round_duration_secs = ?1, active_started_at = '' WHERE id = ?2",
            params![next_dur as i64, t.id],
        );
    }
}

/// 直接累加某成员在当前期的实际运行秒数（用于独立补充回合等非主循环执行）。
pub(crate) fn add_task_round_duration_secs_conn(
    conn: &Connection,
    task_id: &str,
    delta_secs: u64,
) -> Result<(), String> {
    if delta_secs == 0 {
        return Ok(());
    }
    let bounded = delta_secs.min(24 * 3600) as i64;
    let now = now_ts();
    conn.execute(
        "UPDATE team_tasks
         SET round_duration_secs = COALESCE(round_duration_secs, 0) + ?1, updated_at = ?2
         WHERE id = ?3",
        params![bounded, now, task_id],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub(crate) fn load_events_for_run_conn(
    conn: &Connection,
    run_id: &str,
    after_seq: i64,
    limit: usize,
) -> Result<Vec<TeamEvent>, String> {
    let lim = limit.clamp(1, 500) as i64;
    let mut stmt = conn
        .prepare(
            "SELECT seq, run_id, ts, kind, task_id, actor, summary, detail
             FROM team_events
             WHERE run_id = ?1 AND seq > ?2
             ORDER BY seq ASC
             LIMIT ?3",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![run_id, after_seq, lim], |r| {
            Ok(TeamEvent {
                seq: r.get(0)?,
                run_id: r.get(1)?,
                ts: r.get(2)?,
                kind: r.get(3)?,
                task_id: r.get(4)?,
                actor: r.get(5)?,
                summary: r.get(6)?,
                detail: r.get(7)?,
            })
        })
        .map_err(|e| e.to_string())?;
    Ok(rows.flatten().collect())
}

fn row_to_round(r: &rusqlite::Row<'_>) -> rusqlite::Result<TeamRound> {
    let round_no_i64: i64 = r.get(0)?;
    let requires_db_i64: i64 = r.get(5)?;
    let tasks_json: String = r.get(11)?;
    let contracts_json: String = r.get(12)?;
    let patches_json: String = r.get(15).unwrap_or_else(|_| "[]".into());
    Ok(TeamRound {
        round_no: u32::try_from(round_no_i64.max(1)).unwrap_or(1),
        title: r.get(1)?,
        requirement: r.get(2)?,
        status: r.get(3)?,
        stage: r.get(4)?,
        requires_db: requires_db_i64 != 0,
        execution_plan: r.get(6)?,
        sql_schema_draft: r.get(7)?,
        interface_spec: r.get(8)?,
        delivery_sql: r.get(9)?,
        rework_sql_patches: serde_json::from_str(&patches_json).unwrap_or_default(),
        synthesis_report: r.get(10)?,
        tasks: serde_json::from_str(&tasks_json).unwrap_or_default(),
        contracts: serde_json::from_str(&contracts_json).unwrap_or_default(),
        created_at: r.get(13)?,
        finished_at: r.get(14)?,
    })
}

pub(crate) fn load_rounds_for_run_conn(
    conn: &Connection,
    run_id: &str,
) -> Result<Vec<TeamRound>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT round_no, title, requirement, status, stage, requires_db,
                    execution_plan, sql_schema_draft, interface_spec, delivery_sql,
                    synthesis_report, tasks_snapshot_json, contracts_snapshot_json,
                    created_at, finished_at, rework_sql_patches_json
             FROM team_rounds
             WHERE run_id = ?1
             ORDER BY round_no ASC",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![run_id], row_to_round)
        .map_err(|e| e.to_string())?;
    Ok(rows.flatten().collect())
}

pub(crate) fn load_round_conn(
    conn: &Connection,
    run_id: &str,
    round_no: u32,
) -> Result<Option<TeamRound>, String> {
    conn.query_row(
        "SELECT round_no, title, requirement, status, stage, requires_db,
                execution_plan, sql_schema_draft, interface_spec, delivery_sql,
                synthesis_report, tasks_snapshot_json, contracts_snapshot_json,
                created_at, finished_at, rework_sql_patches_json
         FROM team_rounds
         WHERE run_id = ?1 AND round_no = ?2",
        params![run_id, round_no.max(1) as i64],
        row_to_round,
    )
    .optional()
    .map_err(|e| e.to_string())
}

pub(crate) fn upsert_round_conn(
    conn: &Connection,
    run_id: &str,
    round: &TeamRound,
) -> Result<(), String> {
    let tasks_json = serde_json::to_string(&round.tasks).unwrap_or_else(|_| "[]".into());
    let contracts_json = serde_json::to_string(&round.contracts).unwrap_or_else(|_| "[]".into());
    let patches_json =
        serde_json::to_string(&round.rework_sql_patches).unwrap_or_else(|_| "[]".into());
    conn.execute(
        "INSERT INTO team_rounds (
            run_id, round_no, title, requirement, status, stage, requires_db,
            execution_plan, sql_schema_draft, interface_spec, delivery_sql,
            synthesis_report, tasks_snapshot_json, contracts_snapshot_json,
            created_at, finished_at, rework_sql_patches_json
         ) VALUES (
            ?1, ?2, ?3, ?4, ?5, ?6, ?7,
            ?8, ?9, ?10, ?11,
            ?12, ?13, ?14,
            ?15, ?16, ?17
         )
         ON CONFLICT(run_id, round_no) DO UPDATE SET
            title = excluded.title,
            requirement = excluded.requirement,
            status = excluded.status,
            stage = excluded.stage,
            requires_db = excluded.requires_db,
            execution_plan = excluded.execution_plan,
            sql_schema_draft = excluded.sql_schema_draft,
            interface_spec = excluded.interface_spec,
            delivery_sql = excluded.delivery_sql,
            synthesis_report = excluded.synthesis_report,
            tasks_snapshot_json = excluded.tasks_snapshot_json,
            contracts_snapshot_json = excluded.contracts_snapshot_json,
            created_at = CASE WHEN excluded.created_at != '' THEN excluded.created_at ELSE team_rounds.created_at END,
            finished_at = excluded.finished_at,
            rework_sql_patches_json = excluded.rework_sql_patches_json",
        params![
            run_id,
            round.round_no.max(1) as i64,
            round.title,
            round.requirement,
            round.status,
            round.stage,
            i64::from(round.requires_db),
            round.execution_plan,
            round.sql_schema_draft,
            round.interface_spec,
            round.delivery_sql,
            round.synthesis_report,
            tasks_json,
            contracts_json,
            round.created_at,
            round.finished_at,
            patches_json,
        ],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// 根据成员当前运行态构建单期快照节点；未参与本期的成员 `participated = false` 且 `touched_files` 为空。
pub(crate) fn build_round_task_snapshot(
    task: &TeamTask,
    participated: bool,
    instruction: &str,
    use_cumulative_fallback: bool,
) -> TeamRoundTaskSnapshot {
    if participated {
        let files = if !task.round_touched_files.is_empty() {
            task.round_touched_files.clone()
        } else if use_cumulative_fallback {
            task.touched_files.clone()
        } else {
            Vec::new()
        };
        TeamRoundTaskSnapshot {
            id: task.id.clone(),
            domain: task.domain.clone(),
            project_name: task.project_name.clone(),
            title: task.title.clone(),
            status: task.status.clone(),
            participated: true,
            wave: task.wave,
            repair_count: task.repair_count,
            working_dir: task.working_dir.clone(),
            agent_id: task.agent_id.clone(),
            model: task.model.clone(),
            session_id: task.session_id.clone(),
            instruction: instruction.to_string(),
            contract_summary: task.contract_summary.clone(),
            last_output_excerpt: task.last_output_excerpt.clone(),
            verify_verdict: task.verify_verdict.clone(),
            verify_feedback: task.verify_feedback.clone(),
            touched_files: files,
            duration_secs: task.round_duration_secs,
            started_at: task.started_at.clone(),
            finished_at: task.finished_at.clone(),
        }
    } else {
        TeamRoundTaskSnapshot {
            id: task.id.clone(),
            domain: task.domain.clone(),
            project_name: task.project_name.clone(),
            title: task.title.clone(),
            status: task.status.clone(),
            participated: false,
            wave: task.wave,
            repair_count: 0,
            working_dir: task.working_dir.clone(),
            agent_id: task.agent_id.clone(),
            model: task.model.clone(),
            session_id: task.session_id.clone(),
            instruction: String::new(),
            contract_summary: String::new(),
            last_output_excerpt: String::new(),
            verify_verdict: String::new(),
            verify_feedback: String::new(),
            touched_files: Vec::new(),
            duration_secs: 0,
            started_at: String::new(),
            finished_at: String::new(),
        }
    }
}

/// 将各期 `delivery_sql` 按期号升序分段汇总为整单 `run.delivery_sql`。
pub(crate) fn aggregate_rounds_delivery_sql(rounds: &[TeamRound]) -> String {
    let mut non_empty: Vec<&TeamRound> = rounds
        .iter()
        .filter(|r| !r.delivery_sql.trim().is_empty())
        .collect();
    non_empty.sort_by_key(|r| r.round_no);
    if non_empty.is_empty() {
        return String::new();
    }
    if non_empty.len() == 1 && non_empty[0].round_no == 1 {
        return non_empty[0].delivery_sql.trim().to_string();
    }
    non_empty
        .into_iter()
        .map(|r| {
            let label = if r.title.trim().is_empty() {
                format!("第 {} 期", r.round_no)
            } else {
                format!("第 {} 期 · {}", r.round_no, r.title.trim())
            };
            format!("-- === {label} SQL ===\n\n{}", r.delivery_sql.trim())
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// 开新一期前，确保当前已完成的期号已经落库到 `team_rounds`（兼容旧历史单无 `team_rounds` 记录场景）。
pub(crate) fn ensure_completed_round_snapshot_conn(
    conn: &Connection,
    run: &TeamRun,
    tasks: &[TeamTask],
    contracts: &[TeamContract],
) -> Result<(), String> {
    let round_no = run.current_round_no.max(1);
    let existing = load_round_conn(conn, &run.id, round_no)?;
    if existing
        .as_ref()
        .is_some_and(|r| r.status == "completed" && !r.tasks.is_empty())
    {
        return Ok(());
    }
    let now = now_ts();
    let prev_map: std::collections::HashMap<String, TeamRoundTaskSnapshot> = existing
        .as_ref()
        .map(|r| r.tasks.iter().map(|t| (t.id.clone(), t.clone())).collect())
        .unwrap_or_default();

    let use_cumulative = round_no == 1;
    let task_snaps: Vec<TeamRoundTaskSnapshot> = tasks
        .iter()
        .map(|t| {
            let (participated, inst) = if let Some(prev) = prev_map.get(&t.id) {
                (prev.participated, prev.instruction.clone())
            } else if round_no == 1 {
                let fallback_inst = if !t.custom_prompt.trim().is_empty() {
                    t.custom_prompt.clone()
                } else {
                    t.description.clone()
                };
                (true, fallback_inst)
            } else {
                (!t.round_touched_files.is_empty(), t.description.clone())
            };
            build_round_task_snapshot(t, participated, &inst, use_cumulative)
        })
        .collect();

    let created_at = existing
        .as_ref()
        .map(|r| r.created_at.clone())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| run.created_at.clone());
    let finished_at = if !run.finished_at.trim().is_empty() {
        run.finished_at.clone()
    } else {
        now
    };

    let round = TeamRound {
        round_no,
        title: existing
            .as_ref()
            .map(|r| r.title.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                if round_no == 1 {
                    if run.title.trim().is_empty() {
                        "第 1 期交付".to_string()
                    } else {
                        run.title.clone()
                    }
                } else {
                    format!("第 {} 期改造", round_no)
                }
            }),
        requirement: existing
            .as_ref()
            .map(|r| r.requirement.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| run.user_goal.clone()),
        status: "completed".to_string(),
        stage: if run.stage.trim().is_empty() {
            "completed".to_string()
        } else {
            run.stage.clone()
        },
        requires_db: existing
            .as_ref()
            .map(|r| r.requires_db)
            .unwrap_or(run.requires_db),
        execution_plan: existing
            .as_ref()
            .map(|r| r.execution_plan.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                if round_no == 1 {
                    run.execution_plan.clone()
                } else {
                    String::new()
                }
            }),
        sql_schema_draft: existing
            .as_ref()
            .map(|r| r.sql_schema_draft.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                if round_no == 1 {
                    run.sql_schema_draft.clone()
                } else {
                    String::new()
                }
            }),
        interface_spec: existing
            .as_ref()
            .map(|r| r.interface_spec.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                if round_no == 1 {
                    run.interface_spec.clone()
                } else {
                    String::new()
                }
            }),
        delivery_sql: existing
            .as_ref()
            .map(|r| r.delivery_sql.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                if round_no == 1 {
                    run.delivery_sql.clone()
                } else {
                    String::new()
                }
            }),
        rework_sql_patches: existing
            .as_ref()
            .map(|r| r.rework_sql_patches.clone())
            .unwrap_or_default(),
        synthesis_report: existing
            .as_ref()
            .map(|r| r.synthesis_report.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| run.synthesis_report.clone()),
        tasks: task_snaps,
        contracts: existing
            .as_ref()
            .map(|r| r.contracts.clone())
            .filter(|c| !c.is_empty())
            .unwrap_or_else(|| contracts.to_vec()),
        created_at,
        finished_at,
    };
    upsert_round_conn(conn, &run.id, &round)
}

pub(crate) fn load_run_detail_conn(
    conn: &Connection,
    run_id: &str,
    after_seq: i64,
) -> Result<Option<TeamRunDetail>, String> {
    let Some(run) = load_run_conn(conn, run_id)? else {
        return Ok(None);
    };
    let tasks = load_tasks_for_run_conn(conn, run_id)?;
    let contracts = load_contracts_for_run_conn(conn, run_id)?;
    let events = load_events_for_run_conn(conn, run_id, after_seq, 300)?;
    let rounds = load_rounds_for_run_conn(conn, run_id)?;
    Ok(Some(TeamRunDetail {
        run,
        tasks,
        contracts,
        events,
        rounds,
    }))
}

pub(crate) fn create_run_with_tasks_conn(
    conn: &mut Connection,
    run: &TeamRun,
    tasks: &[TeamTask],
) -> Result<(), String> {
    let images_json = serde_json::to_string(&run.goal_images).unwrap_or_else(|_| "[]".into());
    let mut sanitized_overrides = run.prompt_overrides.clone();
    sanitized_overrides.retain(|k, v| !k.trim().is_empty() && !v.trim().is_empty());
    let overrides_json =
        serde_json::to_string(&sanitized_overrides).unwrap_or_else(|_| "{}".into());
    let clarifications_json =
        serde_json::to_string(&run.clarifications).unwrap_or_else(|_| "[]".into());
    let merged_bound_projects = merge_bound_projects(&run.bound_projects, tasks);
    let bound_projects_json =
        serde_json::to_string(&merged_bound_projects).unwrap_or_else(|_| "[]".into());
    let clean_sql_wd = clean_path_str(&run.sql_working_dir);
    let clean_sql_agent = if run.sql_agent_id.trim().is_empty() {
        "none"
    } else {
        run.sql_agent_id.trim()
    };
    let clean_lead_agent = if run.lead_agent_id.trim().is_empty() {
        "none"
    } else {
        run.lead_agent_id.trim()
    };
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    tx.execute(
        "INSERT INTO team_runs (
            id, title, user_goal, mode, status, revision, auto_verify, max_repairs,
            lead_model, source_triage_id, synthesis_report, created_at, updated_at, finished_at,
            stage, requires_db, execution_plan, sql_schema_draft, interface_spec, delivery_sql, goal_images_json,
            sql_working_dir, sql_agent_id, sql_model, sql_session_id, prompt_overrides_json,
            current_round_no, lead_agent_id, clarifications_json, bound_projects_json, lead_session_id
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30, ?31)",
        params![
            run.id,
            run.title,
            run.user_goal,
            run.mode,
            run.status,
            run.revision.max(1) as i64,
            i64::from(run.auto_verify),
            run.max_repairs.min(HARD_CAP_MAX_REPAIRS) as i64,
            run.lead_model,
            run.source_triage_id,
            run.synthesis_report,
            run.created_at,
            run.updated_at,
            run.finished_at,
            run.stage,
            i64::from(run.requires_db),
            run.execution_plan,
            run.sql_schema_draft,
            run.interface_spec,
            run.delivery_sql,
            images_json,
            clean_sql_wd,
            clean_sql_agent,
            run.sql_model.trim(),
            run.sql_session_id.trim(),
            overrides_json,
            run.current_round_no.max(1) as i64,
            clean_lead_agent,
            clarifications_json,
            bound_projects_json,
            run.lead_session_id.trim(),
        ],
    )
    .map_err(|e| e.to_string())?;

    for task in tasks {
        insert_task_row(&tx, task)?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(())
}

fn insert_task_row(conn: &Connection, task: &TeamTask) -> Result<(), String> {
    let deps_json = serde_json::to_string(&task.depends_on).unwrap_or_else(|_| "[]".into());
    let files_json = serde_json::to_string(&task.touched_files).unwrap_or_else(|_| "[]".into());
    let round_files_json =
        serde_json::to_string(&task.round_touched_files).unwrap_or_else(|_| "[]".into());
    let images_json = serde_json::to_string(&task.images).unwrap_or_else(|_| "[]".into());
    conn.execute(
        "INSERT INTO team_tasks (
            id, run_id, domain, title, description, acceptance_criteria,
            depends_on_json, wave, sort_order, working_dir, project_hash,
            agent_id, agent_label, model, session_id, status, attempt, attempt_id,
            repair_count, contract_summary, last_output_excerpt, verify_verdict,
            verify_feedback, touched_files_json, started_at, updated_at, finished_at,
            project_slot_id, project_name, avatar_id, custom_prompt, images_json, revision_note,
            round_touched_files_json, delivered_sql, rework_sql, round_duration_secs, active_started_at
         ) VALUES (
            ?1, ?2, ?3, ?4, ?5, ?6,
            ?7, ?8, ?9, ?10, ?11,
            ?12, ?13, ?14, ?15, ?16, ?17, ?18,
            ?19, ?20, ?21, ?22,
            ?23, ?24, ?25, ?26, ?27,
            ?28, ?29, ?30, ?31, ?32, ?33, ?34, ?35, ?36, ?37, ?38
         )",
        params![
            task.id,
            task.run_id,
            normalize_domain(&task.domain),
            task.title,
            task.description,
            task.acceptance_criteria,
            deps_json,
            task.wave as i64,
            task.sort_order as i64,
            task.working_dir,
            task.project_hash,
            if task.agent_id.trim().is_empty() {
                "none"
            } else {
                task.agent_id.trim()
            },
            task.agent_label,
            task.model,
            task.session_id,
            task.status,
            task.attempt as i64,
            task.attempt_id,
            task.repair_count as i64,
            task.contract_summary,
            task.last_output_excerpt,
            task.verify_verdict,
            task.verify_feedback,
            files_json,
            task.started_at,
            task.updated_at,
            task.finished_at,
            task.project_slot_id,
            task.project_name,
            task.avatar_id,
            task.custom_prompt,
            images_json,
            task.revision_note,
            round_files_json,
            task.delivered_sql,
            task.rework_sql,
            task.round_duration_secs as i64,
            task.active_started_at,
        ],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

fn binding_dirs_equal(a: &str, b: &str) -> bool {
    let a = clean_path_str(a);
    let b = clean_path_str(b);
    if a.is_empty() || b.is_empty() {
        return a == b;
    }
    super::sessions::same_project(std::path::Path::new(&a), std::path::Path::new(&b))
}

// Only editable fields come from the client. Runtime and attempt fencing belong to the DB.
fn task_for_draft(client: &TeamTask, old: Option<&TeamTask>, run_id: &str, now: &str) -> TeamTask {
    let mut task = client.clone();
    task.run_id = run_id.to_string();
    task.working_dir = clean_path_str(&client.working_dir);
    let retained = old.filter(|old| binding_dirs_equal(&old.working_dir, &task.working_dir));
    task.session_id = retained.map(|t| t.session_id.clone()).unwrap_or_default();
    task.project_hash = retained.map(|t| t.project_hash.clone()).unwrap_or_default();
    task.status = retained
        .map(|t| t.status.clone())
        .unwrap_or_else(|| "pending".into());
    task.attempt = retained.map(|t| t.attempt).unwrap_or_default();
    task.attempt_id = retained.map(|t| t.attempt_id.clone()).unwrap_or_default();
    task.repair_count = retained.map(|t| t.repair_count).unwrap_or_default();
    task.contract_summary = retained
        .map(|t| t.contract_summary.clone())
        .unwrap_or_default();
    task.last_output_excerpt = retained
        .map(|t| t.last_output_excerpt.clone())
        .unwrap_or_default();
    task.verify_verdict = retained
        .map(|t| t.verify_verdict.clone())
        .unwrap_or_default();
    task.verify_feedback = retained
        .map(|t| t.verify_feedback.clone())
        .unwrap_or_default();
    task.touched_files = retained
        .map(|t| t.touched_files.clone())
        .unwrap_or_default();
    task.round_touched_files = retained
        .map(|t| t.round_touched_files.clone())
        .unwrap_or_default();
    task.delivered_sql = retained
        .map(|t| t.delivered_sql.clone())
        .unwrap_or_default();
    task.rework_sql = retained.map(|t| t.rework_sql.clone()).unwrap_or_default();
    task.round_duration_secs = retained.map(|t| t.round_duration_secs).unwrap_or(0);
    task.active_started_at = retained
        .map(|t| t.active_started_at.clone())
        .unwrap_or_default();
    task.revision_note = if client.revision_note.trim().is_empty() {
        retained
            .map(|t| t.revision_note.clone())
            .unwrap_or_default()
    } else {
        client.revision_note.clone()
    };
    task.images = client.images.iter().take(4).cloned().collect();
    task.started_at = retained.map(|t| t.started_at.clone()).unwrap_or_default();
    task.finished_at = retained.map(|t| t.finished_at.clone()).unwrap_or_default();
    task.updated_at = now.to_string();
    task
}

#[derive(Debug, Default)]
pub(crate) struct RunDraftExtras<'a> {
    pub(crate) sql_working_dir: Option<&'a str>,
    pub(crate) sql_agent_id: Option<&'a str>,
    pub(crate) sql_model: Option<&'a str>,
    pub(crate) interface_spec: Option<&'a str>,
    pub(crate) prompt_overrides: Option<&'a BTreeMap<String, String>>,
    pub(crate) lead_agent_id: Option<&'a str>,
    pub(crate) clarifications: Option<&'a [PlanClarificationItem]>,
}

/// CAS 更新任务草稿（校验 `expected_revision`，仅允许在非 `running` 态下整单编辑任务拓扑）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn update_run_draft_cas_conn(
    conn: &mut Connection,
    run_id: &str,
    expected_revision: Option<u64>,
    title: &str,
    auto_verify: bool,
    max_repairs: u32,
    lead_model: &str,
    requires_db: Option<bool>,
    tasks: &[TeamTask],
    extras: &RunDraftExtras<'_>,
) -> Result<u64, String> {
    let cur = load_run_conn(conn, run_id)?.ok_or_else(|| format!("未找到任务: {run_id}"))?;
    if cur.status == "running" {
        return Err("任务正在执行中，请先暂停后再调整任务结构".to_string());
    }
    if let Some(exp) = expected_revision {
        if exp != cur.revision {
            return Err(format!(
                "任务版本已变更（本地 v{exp} != 最新 v{}），已刷新最新状态",
                cur.revision
            ));
        }
    }

    let next_rev = cur.revision.saturating_add(1);
    let now = now_ts();
    let effective_title = if title.trim().is_empty() {
        cur.title.as_str()
    } else {
        title.trim()
    };
    let req_db_val = requires_db.map(i64::from);
    let sql_wd_val = extras.sql_working_dir.map(clean_path_str);
    let sql_aid_val = extras.sql_agent_id.map(|s| {
        let t = s.trim();
        if t.is_empty() {
            "none".to_string()
        } else {
            t.to_string()
        }
    });
    let sql_mdl_val = extras.sql_model.map(|s| s.trim().to_string());
    let lead_aid_val = extras.lead_agent_id.map(|s| {
        let t = s.trim();
        if t.is_empty() {
            "none".to_string()
        } else {
            t.to_string()
        }
    });
    let spec_val = extras.interface_spec.map(str::to_string);
    let overrides_val = extras.prompt_overrides.map(|m| {
        let mut sanitized = m.clone();
        sanitized.retain(|k, v| !k.trim().is_empty() && !v.trim().is_empty());
        serde_json::to_string(&sanitized).unwrap_or_else(|_| "{}".into())
    });
    let clarifications_val = extras
        .clarifications
        .map(|items| serde_json::to_string(items).unwrap_or_else(|_| "[]".into()));
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    let old_tasks = load_tasks_for_run_conn(&tx, run_id)?;
    let sql_dir_changed = sql_wd_val
        .as_ref()
        .map_or(false, |wd| !binding_dirs_equal(wd, &cur.sql_working_dir));
    let changed = tx
        .execute(
            "UPDATE team_runs
             SET title = ?1, auto_verify = ?2, max_repairs = ?3, lead_model = ?4,
                 requires_db = COALESCE(?5, requires_db),
                 sql_working_dir = COALESCE(?6, sql_working_dir),
                 sql_agent_id = COALESCE(?7, sql_agent_id),
                 sql_model = COALESCE(?8, sql_model),
                 prompt_overrides_json = COALESCE(?9, prompt_overrides_json),
                 sql_session_id = CASE WHEN ?14 THEN '' ELSE sql_session_id END,
                 interface_spec = COALESCE(?15, interface_spec),
                 lead_agent_id = COALESCE(?16, lead_agent_id),
                 clarifications_json = COALESCE(?17, clarifications_json),
                 revision = ?10, updated_at = ?11
             WHERE id = ?12 AND revision = ?13",
            params![
                effective_title,
                i64::from(auto_verify),
                max_repairs.min(HARD_CAP_MAX_REPAIRS) as i64,
                lead_model.trim(),
                req_db_val,
                sql_wd_val,
                sql_aid_val,
                sql_mdl_val,
                overrides_val,
                next_rev as i64,
                now,
                run_id,
                cur.revision as i64,
                sql_dir_changed,
                spec_val,
                lead_aid_val,
                clarifications_val,
            ],
        )
        .map_err(|e| e.to_string())?;
    if changed == 0 {
        return Err("并发保存冲突（CAS revision mismatch），请重试".to_string());
    }

    tx.execute("DELETE FROM team_tasks WHERE run_id = ?1", params![run_id])
        .map_err(|e| e.to_string())?;
    for task in tasks {
        let old = old_tasks.iter().find(|old| old.id == task.id);
        let sanitized = task_for_draft(task, old, run_id, &now);
        if old.map_or(false, |old| {
            !binding_dirs_equal(&old.working_dir, &task.working_dir)
        }) {
            tx.execute(
                "DELETE FROM team_contracts WHERE run_id = ?1 AND from_task_id = ?2",
                params![run_id, task.id],
            )
            .map_err(|e| e.to_string())?;
        }
        insert_task_row(&tx, &sanitized)?;
    }
    if let Some(ref sp) = spec_val {
        let _ = tx.execute(
            "UPDATE team_contracts SET schema_or_api = ?1 WHERE run_id = ?2 AND from_task_id = 'lead_contract'",
            params![truncate_chars_safe(sp, MAX_CONTRACT_CHARS), run_id],
        );
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(next_rev)
}

pub(crate) fn update_run_lead_agent_conn(
    conn: &Connection,
    run_id: &str,
    lead_agent_id: &str,
) -> Result<(), String> {
    let now = now_ts();
    let aid = if lead_agent_id.trim().is_empty() {
        "none"
    } else {
        lead_agent_id.trim()
    };
    conn.execute(
        "UPDATE team_runs SET lead_agent_id = ?1, revision = revision + 1, updated_at = ?2 WHERE id = ?3",
        params![aid, now, run_id],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// 更新本单主控持久会话 ID；返回 `(是否命中并更新了任务单, 被替换的旧会话 ID)`。
pub(crate) fn update_run_lead_session_conn(
    conn: &Connection,
    run_id: &str,
    lead_session_id: &str,
) -> Result<(bool, Option<String>), String> {
    let rid = run_id.trim();
    if rid.is_empty() {
        return Ok((false, None));
    }
    let existing: Option<String> = conn
        .query_row(
            "SELECT lead_session_id FROM team_runs WHERE id = ?1",
            params![rid],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    let Some(prev_raw) = existing else {
        return Ok((false, None));
    };
    let next_sid = lead_session_id.trim();
    let prev_sid = prev_raw.trim().to_string();
    let now = now_ts();
    conn.execute(
        "UPDATE team_runs SET lead_session_id = ?1, updated_at = ?2 WHERE id = ?3",
        params![next_sid, now, rid],
    )
    .map_err(|e| e.to_string())?;
    let replaced = (!prev_sid.is_empty() && prev_sid != next_sid).then_some(prev_sid);
    Ok((true, replaced))
}

pub(crate) fn set_run_status_conn(
    conn: &Connection,
    run_id: &str,
    status: &str,
    synthesis_report: Option<&str>,
) -> Result<(), String> {
    let now = now_ts();
    let finished = if matches!(status, "completed" | "failed" | "cancelled") {
        now.as_str()
    } else {
        ""
    };
    if let Some(report) = synthesis_report {
        conn.execute(
            "UPDATE team_runs
             SET status = ?1, synthesis_report = ?2, revision = revision + 1,
                 updated_at = ?3, finished_at = CASE WHEN ?4 != '' THEN ?4 ELSE finished_at END
             WHERE id = ?5",
            params![status, report, now, finished, run_id],
        )
        .map_err(|e| e.to_string())?;
    } else {
        conn.execute(
            "UPDATE team_runs
             SET status = ?1, revision = revision + 1,
                 updated_at = ?2, finished_at = CASE WHEN ?3 != '' THEN ?3 ELSE finished_at END
             WHERE id = ?4",
            params![status, now, finished, run_id],
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub(crate) fn update_run_design_conn(
    conn: &mut Connection,
    run_id: &str,
    title: Option<&str>,
    status: &str,
    stage: &str,
    requires_db: bool,
    execution_plan: &str,
    sql_schema_draft: &str,
    clarifications: Option<&[PlanClarificationItem]>,
    tasks: Option<&[TeamTask]>,
) -> Result<(), String> {
    let now = now_ts();
    let clar_json =
        clarifications.map(|items| serde_json::to_string(items).unwrap_or_else(|_| "[]".into()));
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    if let Some(t) = title.map(str::trim).filter(|s| !s.is_empty()) {
        tx.execute(
            "UPDATE team_runs
             SET title = ?1, status = ?2, stage = ?3, requires_db = ?4,
                 execution_plan = ?5, sql_schema_draft = ?6,
                 clarifications_json = COALESCE(?9, clarifications_json),
                 revision = revision + 1, updated_at = ?7
             WHERE id = ?8",
            params![
                t,
                status,
                stage,
                i64::from(requires_db),
                execution_plan,
                sql_schema_draft,
                now,
                run_id,
                clar_json,
            ],
        )
        .map_err(|e| e.to_string())?;
    } else {
        tx.execute(
            "UPDATE team_runs
             SET status = ?1, stage = ?2, requires_db = ?3,
                 execution_plan = ?4, sql_schema_draft = ?5,
                 clarifications_json = COALESCE(?8, clarifications_json),
                 revision = revision + 1, updated_at = ?6
             WHERE id = ?7",
            params![
                status,
                stage,
                i64::from(requires_db),
                execution_plan,
                sql_schema_draft,
                now,
                run_id,
                clar_json,
            ],
        )
        .map_err(|e| e.to_string())?;
    }
    if let Some(new_tasks) = tasks {
        tx.execute("DELETE FROM team_tasks WHERE run_id = ?1", params![run_id])
            .map_err(|e| e.to_string())?;
        for task in new_tasks {
            insert_task_row(&tx, task)?;
        }
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(())
}

pub(crate) fn reset_run_to_team_binding_conn(
    conn: &Connection,
    run_id: &str,
) -> Result<(), String> {
    transition_run_stage_conn(conn, run_id, "draft", "team_binding", None)
}

pub(crate) fn transition_run_stage_conn(
    conn: &Connection,
    run_id: &str,
    status: &str,
    stage: &str,
    requires_db: Option<bool>,
) -> Result<(), String> {
    let cur = load_run_conn(conn, run_id)?.ok_or_else(|| format!("未找到任务: {run_id}"))?;
    if cur.status == "running" {
        return Err("任务正在执行中，请先暂停后再切换阶段".to_string());
    }
    let now = now_ts();
    let req_db = requires_db.unwrap_or(cur.requires_db);
    conn.execute(
        "UPDATE team_runs
         SET status = ?1, stage = ?2, requires_db = ?3, revision = revision + 1, updated_at = ?4
         WHERE id = ?5",
        params![status, stage, i64::from(req_db), now, run_id],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// 阶段 2 → 阶段 3：用户确认数据库表结构定稿后，进入研发团队配置阶段，并顺手用 SQL 参考目录预填未绑定目录的后端智能体。
pub(crate) fn confirm_sql_to_team_binding_conn(
    conn: &Connection,
    run_id: &str,
    execution_plan: Option<&str>,
    sql_schema_draft: Option<&str>,
) -> Result<(), String> {
    let cur = load_run_conn(conn, run_id)?.ok_or_else(|| format!("未找到任务: {run_id}"))?;
    if cur.status == "running" {
        return Err("任务正在执行中，请先暂停后再操作".to_string());
    }
    update_run_design_texts_conn(conn, run_id, execution_plan, sql_schema_draft)?;
    transition_run_stage_conn(conn, run_id, "draft", "team_binding", Some(true))?;

    // 若 SQL 阶段绑定的目录确实包含应用源码（而非纯 SQL 脚本目录或空目录），且后端智能体目录为空，自动预填避免重复选择
    let candidate_sql_wd = if !clean_path_str(&cur.sql_working_dir).is_empty() {
        clean_path_str(&cur.sql_working_dir)
    } else if let Ok(presets) = load_role_presets_conn(conn) {
        presets
            .into_iter()
            .find(|p| {
                normalize_domain(&p.domain) == "sql" && !clean_path_str(&p.working_dir).is_empty()
            })
            .map(|p| clean_path_str(&p.working_dir))
            .unwrap_or_default()
    } else {
        String::new()
    };
    if !candidate_sql_wd.is_empty()
        && super::prompts::inspect_dir_profile(std::path::Path::new(&candidate_sql_wd)).kind
            == super::prompts::DirProfileKind::Codebase
    {
        let _ = conn.execute(
            "UPDATE team_tasks
             SET working_dir = ?1, updated_at = ?2
             WHERE run_id = ?3 AND domain = 'backend' AND TRIM(working_dir) = ''",
            params![candidate_sql_wd, now_ts(), run_id],
        );
    }
    Ok(())
}

pub(crate) fn update_run_sql_binding_conn(
    conn: &Connection,
    run_id: &str,
    sql_working_dir: Option<&str>,
    sql_agent_id: Option<&str>,
    sql_model: Option<&str>,
    sql_session_id: Option<&str>,
) -> Result<(), String> {
    let now = now_ts();
    let wd_val = sql_working_dir.map(clean_path_str);
    let aid_val = sql_agent_id.map(|s| {
        let t = s.trim();
        if t.is_empty() {
            "none".to_string()
        } else {
            t.to_string()
        }
    });
    let mdl_val = sql_model.map(|s| s.trim().to_string());
    let sid_val = sql_session_id.map(|s| s.trim().to_string());
    let dir_changed = if let Some(wd) = &wd_val {
        let cur = load_run_conn(conn, run_id)?.ok_or_else(|| format!("未找到任务: {run_id}"))?;
        !binding_dirs_equal(wd, &cur.sql_working_dir)
    } else {
        false
    };
    conn.execute(
        "UPDATE team_runs
         SET sql_working_dir = COALESCE(?1, sql_working_dir),
             sql_agent_id = COALESCE(?2, sql_agent_id),
             sql_model = COALESCE(?3, sql_model),
             sql_session_id = CASE
                 WHEN ?1 IS NOT NULL AND ?7 THEN ''
                 ELSE COALESCE(?4, sql_session_id) END,
             updated_at = ?5
         WHERE id = ?6",
        params![wd_val, aid_val, mdl_val, sid_val, now, run_id, dir_changed],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub(crate) fn update_run_design_texts_conn(
    conn: &Connection,
    run_id: &str,
    execution_plan: Option<&str>,
    sql_schema_draft: Option<&str>,
) -> Result<(), String> {
    let now = now_ts();
    if let Some(plan) = execution_plan {
        conn.execute(
            "UPDATE team_runs SET execution_plan = ?1, updated_at = ?2 WHERE id = ?3",
            params![plan, now, run_id],
        )
        .map_err(|e| e.to_string())?;
    }
    if let Some(sql) = sql_schema_draft {
        conn.execute(
            "UPDATE team_runs SET sql_schema_draft = ?1, updated_at = ?2 WHERE id = ?3",
            params![sql, now, run_id],
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// 在全流程任意阶段（包括运行中途、暂停、已完成）向任务单安全追加新成员与可选接口契约补充，绝不重置或丢失已有成员状态。
pub(crate) fn append_tasks_to_run_conn(
    conn: &mut Connection,
    run_id: &str,
    new_tasks: &[TeamTask],
    interface_spec_addition: Option<&str>,
    replace_interface_spec: Option<&str>,
) -> Result<u64, String> {
    if new_tasks.is_empty()
        && interface_spec_addition
            .map(|s| s.trim().is_empty())
            .unwrap_or(true)
        && replace_interface_spec.is_none()
    {
        return Err("没有需要插入的新成员或契约内容".to_string());
    }
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    let cur = load_run_conn(&tx, run_id)?.ok_or_else(|| format!("未找到任务: {run_id}"))?;
    if cur.status == "running" && matches!(cur.stage.as_str(), "planning" | "sql_designing") {
        return Err("当前正处于主控拆单/SQL设计阶段，请等待该阶段完成后再插入成员".to_string());
    }

    let now = now_ts();
    let existing = load_tasks_for_run_conn(&tx, run_id)?;
    let existing_ids: std::collections::HashSet<String> =
        existing.iter().map(|t| t.id.clone()).collect();
    let mut combined = existing.clone();
    let mut added_ids: std::collections::HashSet<String> = std::collections::HashSet::new();

    for raw in new_tasks {
        let mut t = raw.clone();
        if t.id.trim().is_empty() || existing_ids.contains(&t.id) || added_ids.contains(&t.id) {
            t.id = new_team_id("tsk");
        }
        added_ids.insert(t.id.clone());
        t.run_id = run_id.to_string();
        t.domain = normalize_domain(&t.domain);
        t.working_dir = clean_path_str(&t.working_dir);
        t.images.truncate(4);
        t.revision_note.clear();
        t.status = "pending".to_string();
        t.attempt = 0;
        t.attempt_id.clear();
        t.repair_count = 0;
        t.session_id.clear();
        t.contract_summary.clear();
        t.last_output_excerpt.clear();
        t.verify_verdict.clear();
        t.verify_feedback.clear();
        t.touched_files.clear();
        t.round_touched_files.clear();
        t.delivered_sql.clear();
        t.rework_sql.clear();
        t.round_duration_secs = 0;
        t.active_started_at.clear();
        t.started_at.clear();
        t.finished_at.clear();
        t.updated_at = now.clone();
        combined.push(t);
    }

    let _ = compute_and_assign_waves(&mut combined)?;

    // 仅更新既有任务的 wave 与 sort_order，保留全部运行态字段与已完成结果
    for task in &combined {
        if existing_ids.contains(&task.id) {
            tx.execute(
                "UPDATE team_tasks SET wave = ?1, sort_order = ?2 WHERE id = ?3",
                params![task.wave as i64, task.sort_order as i64, task.id],
            )
            .map_err(|e| e.to_string())?;
        } else {
            insert_task_row(&tx, task)?;
        }
    }

    let next_spec = if let Some(full) = replace_interface_spec {
        full.to_string()
    } else if let Some(add) = interface_spec_addition
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if cur.interface_spec.trim().is_empty() {
            add.to_string()
        } else {
            format!("{}\n\n{}", cur.interface_spec.trim_end(), add)
        }
    } else {
        cur.interface_spec.clone()
    };

    let (next_status, next_stage) =
        if !new_tasks.is_empty() && matches!(cur.status.as_str(), "completed" | "cancelled") {
            (
                "draft",
                if cur.mode == "triage" {
                    "triage"
                } else {
                    "team_binding"
                },
            )
        } else {
            (cur.status.as_str(), cur.stage.as_str())
        };

    let next_bound_projects = merge_bound_projects(&cur.bound_projects, &combined);
    let bound_projects_json =
        serde_json::to_string(&next_bound_projects).unwrap_or_else(|_| "[]".into());
    let next_rev = cur.revision.saturating_add(1);
    tx.execute(
        "UPDATE team_runs
         SET status = ?1, stage = ?2, interface_spec = ?3, bound_projects_json = ?4, revision = ?5, updated_at = ?6
         WHERE id = ?7",
        params![
            next_status,
            next_stage,
            next_spec,
            bound_projects_json,
            next_rev as i64,
            now,
            run_id
        ],
    )
    .map_err(|e| e.to_string())?;
    if next_spec != cur.interface_spec {
        let _ = tx.execute(
            "UPDATE team_contracts SET schema_or_api = ?1 WHERE run_id = ?2 AND from_task_id = 'lead_contract'",
            params![truncate_chars_safe(&next_spec, MAX_CONTRACT_CHARS), run_id],
        );
    }

    if !new_tasks.is_empty() {
        let names: Vec<String> = combined
            .iter()
            .filter(|t| added_ids.contains(&t.id))
            .map(|t| {
                if t.project_name.trim().is_empty() {
                    format!("{} (Wave {})", t.title, t.wave)
                } else {
                    format!("{} · {} (Wave {})", t.project_name, t.title, t.wave)
                }
            })
            .collect();
        let _ = append_event_conn(
            &tx,
            run_id,
            "task_inserted",
            "",
            "user",
            &format!("插入 {} 位协同成员：{}", added_ids.len(), names.join("、")),
            interface_spec_addition.unwrap_or(""),
        );
    }

    tx.commit().map_err(|e| e.to_string())?;
    Ok(next_rev)
}

#[derive(Debug, Clone)]
pub(crate) struct RevisionTaskTarget {
    pub(crate) task_id: String,
    pub(crate) note: String,
    pub(crate) images: Vec<TeamImage>,
    pub(crate) replace_images: bool,
    pub(crate) extra_depends_on: Vec<String>,
}

/// 发起新一期/定向改造时附带的期次元信息（可选）。
#[derive(Debug, Clone, Default)]
pub(crate) struct RevisionRoundOptions {
    pub(crate) round_requirement: Option<String>,
    pub(crate) round_title: Option<String>,
    pub(crate) requires_sql: Option<bool>,
    pub(crate) sql_note: Option<String>,
    /// 当当前期已 `completed` 时，若为 `true` 则在当前期原地返工修订（不递增 `current_round_no`，保留本期已改动文件与原始期次需求，并在完成后覆盖更新当前期快照）。
    pub(crate) in_place_rework: bool,
    /// 是否为本次选中的改造目标成员清空旧 `session_id` 以开启全新独立子会话并清理其旧会话。
    /// 当开启新一期（`starting_new_round == true`）时始终强制轮换全部旧会话；
    /// 非新一期（如当前期失败/暂停定向修改或原地返工）时，按该开关决定是否对选中成员轮换新会话。
    pub(crate) fresh_sessions: bool,
    /// 本轮原子新增的协同成员（在封存上期快照之后、同一事务内插入，避免先调 `append_tasks` 改脏 `run.status` 导致无法判定开启新一期）。
    pub(crate) new_tasks: Vec<TeamTask>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RetiredSessionRef {
    pub(crate) session_id: String,
    pub(crate) project_hash: String,
}

#[derive(Debug, Clone)]
pub(crate) struct ScheduleRevisionOutcome {
    #[allow(dead_code)]
    pub(crate) revision: u64,
    pub(crate) starting_new_round: bool,
    pub(crate) next_round_no: u32,
    pub(crate) retired_sessions: Vec<RetiredSessionRef>,
    pub(crate) created_task_ids: Vec<String>,
}

/// 安排单成员定向改造或跨成员联动变更：
/// - 若当前期已 `completed` 且非原地返工（开启新一期）：先确保当前期已快照落库到 `team_rounds`，递增 `current_round_no += 1`，
///   收集并清空之前各期与所有成员的旧 `session_id`（保留单调递增的 `attempt` 与既有产出文件），使新一期每个参与成员开启全新独立会话并删除无用的历史期会话；
/// - 仅重置本次受影响成员的状态为 `pending`、清零其 `round_touched_files_json = '[]'` 并写入 `revision_note`（与可选附图、追加前置依赖）；
/// - 其余未勾选成员的 `completed` 状态与既有成果完整保留；
/// - 校验 DAG 无环并自动重算波次，确保下游联动成员等上游改完再开工。
#[allow(clippy::too_many_arguments)]
pub(crate) fn schedule_revision_conn(
    conn: &mut Connection,
    run_id: &str,
    targets: &[RevisionTaskTarget],
    interface_spec_addition: Option<&str>,
    replace_interface_spec: Option<&str>,
    auto_start: bool,
    round_opts: &RevisionRoundOptions,
) -> Result<ScheduleRevisionOutcome, String> {
    if targets.is_empty() {
        return Err("请至少选择一位需要修改或联动的成员".to_string());
    }
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    let cur = load_run_conn(&tx, run_id)?.ok_or_else(|| format!("未找到任务: {run_id}"))?;
    if cur.status == "running" && matches!(cur.stage.as_str(), "planning" | "sql_designing") {
        return Err("当前正处于主控拆单/SQL设计阶段，请稍候再发起变更".to_string());
    }

    let mut all_tasks = load_tasks_for_run_conn(&tx, run_id)?;
    let all_contracts = load_contracts_for_run_conn(&tx, run_id)?;
    let in_place_rework = round_opts.in_place_rework;
    let starting_new_round = cur.status == "completed" && !in_place_rework;
    let rotate_target_sessions = starting_new_round || round_opts.fresh_sessions;
    if starting_new_round {
        // 先用旧期既有成员封存上一期快照，再插入本轮新增成员，避免新成员污染历史快照
        ensure_completed_round_snapshot_conn(&tx, &cur, &all_tasks, &all_contracts)?;
    }
    let next_round_no = if starting_new_round {
        cur.current_round_no.max(1).saturating_add(1)
    } else {
        cur.current_round_no.max(1)
    };
    let existing_round = if !starting_new_round {
        load_round_conn(&tx, run_id, next_round_no)?
    } else {
        None
    };

    let now = now_ts();
    let existing_ids: std::collections::HashSet<String> =
        all_tasks.iter().map(|t| t.id.clone()).collect();
    let mut added_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut created_task_ids: Vec<String> = Vec::new();
    let mut id_remap: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for raw in &round_opts.new_tasks {
        let mut t = raw.clone();
        let orig_id = t.id.trim().to_string();
        if orig_id.is_empty() || existing_ids.contains(&orig_id) || added_ids.contains(&orig_id) {
            t.id = new_team_id("tsk");
        } else {
            t.id = orig_id.clone();
        }
        if !orig_id.is_empty() && orig_id != t.id {
            id_remap.insert(orig_id, t.id.clone());
        }
        added_ids.insert(t.id.clone());
        created_task_ids.push(t.id.clone());
        t.run_id = run_id.to_string();
        t.domain = normalize_domain(&t.domain);
        t.working_dir = clean_path_str(&t.working_dir);
        t.images.truncate(4);
        t.revision_note.clear();
        t.status = "pending".to_string();
        t.attempt = 0;
        t.attempt_id.clear();
        t.repair_count = 0;
        t.session_id.clear();
        t.contract_summary.clear();
        t.last_output_excerpt.clear();
        t.verify_verdict.clear();
        t.verify_feedback.clear();
        t.touched_files.clear();
        t.round_touched_files.clear();
        t.delivered_sql.clear();
        t.rework_sql.clear();
        t.round_duration_secs = 0;
        t.active_started_at.clear();
        t.started_at.clear();
        t.finished_at.clear();
        t.updated_at = now.clone();
        all_tasks.push(t);
    }
    if !id_remap.is_empty() {
        for t in &mut all_tasks {
            if added_ids.contains(&t.id) {
                for dep in &mut t.depends_on {
                    if let Some(mapped) = id_remap.get(dep.as_str()) {
                        *dep = mapped.clone();
                    }
                }
            }
        }
    }

    let remap_id = |raw: &str| -> String {
        let s = raw.trim();
        id_remap.get(s).cloned().unwrap_or_else(|| s.to_string())
    };
    let target_id_set: std::collections::HashSet<String> = targets
        .iter()
        .map(|spec| remap_id(&spec.task_id))
        .filter(|id| !id.is_empty())
        .collect();

    // 收集需要清理的旧会话（去重并尽量保留 project_hash 加速定位删除）
    let mut retired_map: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();
    let mut record_retired = |sid: &str, hash: &str| {
        let s = sid.trim();
        if s.is_empty() {
            return;
        }
        let h = hash.trim();
        let entry = retired_map.entry(s.to_string()).or_default();
        if entry.is_empty() && !h.is_empty() {
            *entry = h.to_string();
        }
    };

    let mut active_keep_sessions: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    if starting_new_round {
        if !cur.sql_session_id.trim().is_empty() {
            record_retired(&cur.sql_session_id, "");
        }
        for t in &all_tasks {
            if !t.session_id.trim().is_empty() {
                record_retired(&t.session_id, &t.project_hash);
            }
        }
    } else {
        if !cur.sql_session_id.trim().is_empty() {
            active_keep_sessions.insert(cur.sql_session_id.trim().to_string());
        }
        for t in &all_tasks {
            let sid = t.session_id.trim();
            if sid.is_empty() {
                continue;
            }
            if rotate_target_sessions && target_id_set.contains(&t.id) {
                record_retired(sid, &t.project_hash);
            } else {
                active_keep_sessions.insert(sid.to_string());
            }
        }
    }

    // 清理所有早于当前期的历史存档快照中的旧 session_id（保留全部交付报告、改表 SQL 与改动文件清单）
    let mut historical_rounds = load_rounds_for_run_conn(&tx, run_id)?;
    for rd in &mut historical_rounds {
        if rd.round_no >= next_round_no {
            continue;
        }
        let mut rd_dirty = false;
        for rt in &mut rd.tasks {
            let sid = rt.session_id.trim().to_string();
            if !sid.is_empty() && !active_keep_sessions.contains(&sid) {
                let known_hash = all_tasks
                    .iter()
                    .find(|t| t.id == rt.id && t.session_id.trim() == sid)
                    .map(|t| t.project_hash.as_str())
                    .unwrap_or("");
                record_retired(&sid, known_hash);
                rt.session_id.clear();
                rd_dirty = true;
            }
        }
        if rd_dirty {
            upsert_round_conn(&tx, run_id, rd)?;
        }
    }

    let valid_ids: std::collections::HashSet<String> =
        all_tasks.iter().map(|t| t.id.clone()).collect();
    let mut updated_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut target_notes: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    let mut target_titles: Vec<String> = Vec::new();
    let mut summary_details: Vec<String> = Vec::new();
    let mut single_target_real_id: String = String::new();

    for spec in targets {
        let tid = remap_id(&spec.task_id);
        let note = spec.note.trim();
        if tid.is_empty() || note.is_empty() {
            return Err("每个需要改造的成员都必须指定 taskId 与修改说明".to_string());
        }
        let task = all_tasks
            .iter_mut()
            .find(|t| t.id == tid)
            .ok_or_else(|| format!("未找到子任务: {tid}"))?;
        if matches!(task.status.as_str(), "running" | "verifying" | "repairing") {
            return Err(format!(
                "成员「{}」正在执行中，请等待其完成或暂停后再发起定向改造",
                task.title
            ));
        }
        if !updated_ids.insert(task.id.clone()) {
            return Err(format!("成员「{}」重复出现在改造列表中", task.title));
        }
        if single_target_real_id.is_empty() {
            single_target_real_id = task.id.clone();
        }
        target_notes.insert(task.id.clone(), note.to_string());
        task.status = "pending".to_string();
        task.attempt_id.clear();
        task.repair_count = 0;
        task.verify_verdict.clear();
        task.verify_feedback.clear();
        task.revision_note = note.to_string();
        task.rework_sql.clear();
        task.active_started_at.clear();
        task.finished_at.clear();
        if starting_new_round {
            task.round_duration_secs = 0;
            task.started_at.clear();
        }
        if !in_place_rework {
            task.round_touched_files.clear();
            task.delivered_sql.clear();
        }
        task.updated_at = now.clone();
        if spec.replace_images {
            task.images = spec.images.iter().take(4).cloned().collect();
        } else if !spec.images.is_empty() {
            for im in &spec.images {
                if task.images.len() >= 4 {
                    break;
                }
                task.images.push(im.clone());
            }
        } else if starting_new_round {
            task.images.clear();
        }
        for dep in &spec.extra_depends_on {
            let dep_id = remap_id(dep);
            if !dep_id.is_empty()
                && dep_id != task.id
                && valid_ids.contains(&dep_id)
                && !task.depends_on.iter().any(|d| d == &dep_id)
            {
                task.depends_on.push(dep_id);
            }
        }
        let label = if task.project_name.trim().is_empty() {
            task.title.clone()
        } else {
            format!("{} · {}", task.project_name, task.title)
        };
        target_titles.push(label.clone());
        summary_details.push(format!("- {label}: {}", truncate_chars_safe(note, 260)));
    }

    let _ = compute_and_assign_waves(&mut all_tasks)?;

    // 开启新一期时清空所有任务的旧期 session_id / project_hash；
    // 同一期定向修改且启用 fresh_sessions 时，仅清空本次选中改造目标的 session_id / project_hash。
    for task in &mut all_tasks {
        if starting_new_round || (rotate_target_sessions && updated_ids.contains(&task.id)) {
            task.session_id.clear();
            task.project_hash.clear();
        }
    }

    for task in &all_tasks {
        if added_ids.contains(&task.id) {
            insert_task_row(&tx, task)?;
        } else if updated_ids.contains(&task.id) {
            let deps_json = serde_json::to_string(&task.depends_on).unwrap_or_else(|_| "[]".into());
            let images_json = serde_json::to_string(&task.images).unwrap_or_else(|_| "[]".into());
            let round_files_json = if in_place_rework {
                serde_json::to_string(&task.round_touched_files).unwrap_or_else(|_| "[]".into())
            } else {
                "[]".to_string()
            };
            let round_delivered_sql = if in_place_rework {
                task.delivered_sql.as_str()
            } else {
                ""
            };
            if rotate_target_sessions {
                tx.execute(
                    "UPDATE team_tasks
                     SET depends_on_json = ?1, wave = ?2, sort_order = ?3,
                         status = 'pending', session_id = '', project_hash = '',
                         attempt_id = '', repair_count = 0,
                         verify_verdict = '', verify_feedback = '',
                         revision_note = ?4, images_json = ?5,
                         round_touched_files_json = ?6, delivered_sql = ?7,
                         rework_sql = '', round_duration_secs = ?10,
                         active_started_at = '', started_at = ?11, finished_at = '',
                         updated_at = ?8
                     WHERE id = ?9",
                    params![
                        deps_json,
                        task.wave as i64,
                        task.sort_order as i64,
                        task.revision_note,
                        images_json,
                        round_files_json,
                        round_delivered_sql,
                        now,
                        task.id,
                        task.round_duration_secs as i64,
                        task.started_at,
                    ],
                )
                .map_err(|e| e.to_string())?;
            } else {
                tx.execute(
                    "UPDATE team_tasks
                     SET depends_on_json = ?1, wave = ?2, sort_order = ?3,
                         status = 'pending', attempt_id = '', repair_count = 0,
                         verify_verdict = '', verify_feedback = '',
                         revision_note = ?4, images_json = ?5,
                         round_touched_files_json = ?6, delivered_sql = ?7,
                         rework_sql = '', round_duration_secs = ?10,
                         active_started_at = '', started_at = ?11, finished_at = '',
                         updated_at = ?8
                     WHERE id = ?9",
                    params![
                        deps_json,
                        task.wave as i64,
                        task.sort_order as i64,
                        task.revision_note,
                        images_json,
                        round_files_json,
                        round_delivered_sql,
                        now,
                        task.id,
                        task.round_duration_secs as i64,
                        task.started_at,
                    ],
                )
                .map_err(|e| e.to_string())?;
            }
        } else if starting_new_round {
            tx.execute(
                "UPDATE team_tasks SET wave = ?1, sort_order = ?2, session_id = '', project_hash = '' WHERE id = ?3",
                params![task.wave as i64, task.sort_order as i64, task.id],
            )
            .map_err(|e| e.to_string())?;
        } else {
            tx.execute(
                "UPDATE team_tasks SET wave = ?1, sort_order = ?2 WHERE id = ?3",
                params![task.wave as i64, task.sort_order as i64, task.id],
            )
            .map_err(|e| e.to_string())?;
        }
    }

    let next_spec = if let Some(full) = replace_interface_spec {
        full.to_string()
    } else if let Some(add) = interface_spec_addition
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if cur.interface_spec.trim().is_empty() {
            add.to_string()
        } else {
            format!("{}\n\n{}", cur.interface_spec.trim_end(), add)
        }
    } else {
        cur.interface_spec.clone()
    };

    let sql_note_clean = round_opts
        .sql_note
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let round_requires_db = round_opts.requires_sql.unwrap_or_else(|| {
        sql_note_clean.is_some() || existing_round.as_ref().is_some_and(|r| r.requires_db)
    }) || sql_note_clean.is_some();
    let next_run_requires_db = cur.requires_db || round_requires_db;
    let next_run_sql_draft = match sql_note_clean.as_deref() {
        Some(note) if !cur.sql_schema_draft.contains(note) => {
            if cur.sql_schema_draft.trim().is_empty() {
                note.to_string()
            } else {
                format!(
                    "{}\n\n### 第 {} 期数据库变更说明\n{}",
                    cur.sql_schema_draft.trim_end(),
                    next_round_no,
                    note
                )
            }
        }
        _ => cur.sql_schema_draft.clone(),
    };

    let next_status = if auto_start { "running" } else { "draft" };
    let next_stage = if cur.mode == "triage" {
        "triage"
    } else if auto_start {
        "executing"
    } else {
        "team_binding"
    };
    let next_bound_projects = merge_bound_projects(&cur.bound_projects, &all_tasks);
    let bound_projects_json =
        serde_json::to_string(&next_bound_projects).unwrap_or_else(|_| "[]".into());
    let next_rev = cur.revision.saturating_add(1);

    tx.execute(
        "UPDATE team_runs
         SET status = ?1, stage = ?2, interface_spec = ?3,
             requires_db = ?4, sql_schema_draft = ?5,
             sql_session_id = CASE WHEN ?6 THEN '' ELSE sql_session_id END,
             current_round_no = ?7, bound_projects_json = ?8, revision = ?9, updated_at = ?10
         WHERE id = ?11",
        params![
            next_status,
            next_stage,
            next_spec,
            i64::from(next_run_requires_db),
            next_run_sql_draft,
            i64::from(starting_new_round),
            next_round_no as i64,
            bound_projects_json,
            next_rev as i64,
            now,
            run_id
        ],
    )
    .map_err(|e| e.to_string())?;

    if next_spec != cur.interface_spec {
        let _ = tx.execute(
            "UPDATE team_contracts SET schema_or_api = ?1 WHERE run_id = ?2 AND from_task_id = 'lead_contract'",
            params![truncate_chars_safe(&next_spec, MAX_CONTRACT_CHARS), run_id],
        );
    }

    // 写入或更新当前期的 `team_rounds` 进行中快照（记录本期参与成员、改造指令与需求说明）
    let prev_round_tasks: std::collections::HashMap<String, TeamRoundTaskSnapshot> = existing_round
        .as_ref()
        .map(|r| r.tasks.iter().map(|t| (t.id.clone(), t.clone())).collect())
        .unwrap_or_default();
    let round_tasks: Vec<TeamRoundTaskSnapshot> = all_tasks
        .iter()
        .map(|t| {
            if let Some(note) = target_notes.get(&t.id) {
                build_round_task_snapshot(t, true, note, false)
            } else if let Some(prev) = prev_round_tasks.get(&t.id) {
                if prev.participated {
                    build_round_task_snapshot(t, true, &prev.instruction, false)
                } else {
                    build_round_task_snapshot(t, false, "", false)
                }
            } else {
                build_round_task_snapshot(t, false, "", false)
            }
        })
        .collect();

    let round_title = if in_place_rework {
        existing_round
            .as_ref()
            .map(|r| r.title.clone())
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                round_opts
                    .round_title
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| format!("第 {} 期改造", next_round_no))
    } else {
        round_opts
            .round_title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                existing_round
                    .as_ref()
                    .map(|r| r.title.clone())
                    .filter(|s| !s.trim().is_empty())
            })
            .unwrap_or_else(|| format!("第 {} 期改造", next_round_no))
    };
    let incoming_req = round_opts
        .round_requirement
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let round_requirement = if in_place_rework {
        let prev_req = existing_round
            .as_ref()
            .map(|r| r.requirement.trim().to_string())
            .filter(|s| !s.is_empty());
        let rework_body = incoming_req.unwrap_or_else(|| summary_details.join("\n"));
        match prev_req {
            Some(prev) if !rework_body.is_empty() && !prev.contains(&rework_body) => {
                format!("{prev}\n\n【本期返工修正】\n{rework_body}")
            }
            Some(prev) => prev,
            None => rework_body,
        }
    } else {
        incoming_req
            .or_else(|| {
                existing_round
                    .as_ref()
                    .map(|r| r.requirement.clone())
                    .filter(|s| !s.trim().is_empty())
            })
            .unwrap_or_else(|| summary_details.join("\n"))
    };
    let round_sql_draft = sql_note_clean.unwrap_or_else(|| {
        existing_round
            .as_ref()
            .map(|r| r.sql_schema_draft.clone())
            .unwrap_or_default()
    });
    let round_interface_spec = if let Some(full) = replace_interface_spec {
        full.to_string()
    } else if let Some(add) = interface_spec_addition
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        add.to_string()
    } else {
        existing_round
            .as_ref()
            .map(|r| r.interface_spec.clone())
            .unwrap_or_default()
    };
    let round_created_at = existing_round
        .as_ref()
        .map(|r| r.created_at.clone())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| now.clone());

    let new_round = TeamRound {
        round_no: next_round_no,
        title: round_title,
        requirement: round_requirement,
        status: next_status.to_string(),
        stage: next_stage.to_string(),
        requires_db: round_requires_db,
        execution_plan: existing_round
            .as_ref()
            .map(|r| r.execution_plan.clone())
            .unwrap_or_default(),
        sql_schema_draft: round_sql_draft,
        interface_spec: round_interface_spec,
        delivery_sql: existing_round
            .as_ref()
            .map(|r| r.delivery_sql.clone())
            .unwrap_or_default(),
        rework_sql_patches: existing_round
            .as_ref()
            .map(|r| r.rework_sql_patches.clone())
            .unwrap_or_default(),
        synthesis_report: String::new(),
        tasks: round_tasks,
        contracts: existing_round
            .as_ref()
            .map(|r| r.contracts.clone())
            .unwrap_or_default(),
        created_at: round_created_at,
        finished_at: String::new(),
    };
    upsert_round_conn(&tx, run_id, &new_round)?;

    if !added_ids.is_empty() {
        let names: Vec<String> = all_tasks
            .iter()
            .filter(|t| added_ids.contains(&t.id))
            .map(|t| {
                if t.project_name.trim().is_empty() {
                    format!("{} (Wave {})", t.title, t.wave)
                } else {
                    format!("{} · {} (Wave {})", t.project_name, t.title, t.wave)
                }
            })
            .collect();
        let _ = append_event_conn(
            &tx,
            run_id,
            "task_inserted",
            "",
            "user",
            &format!(
                "本轮新增 {} 位协同成员：{}",
                added_ids.len(),
                names.join("、")
            ),
            interface_spec_addition.unwrap_or(""),
        );
    }

    let _ = append_event_conn(
        &tx,
        run_id,
        "revision_scheduled",
        if targets.len() == 1 {
            single_target_real_id.as_str()
        } else {
            ""
        },
        "user",
        &format!(
            "发起第 {} 期{}（涉及 {} 位：{}）",
            next_round_no,
            if in_place_rework {
                if targets.len() > 1 {
                    "原地联动返工"
                } else {
                    "原地定向返工"
                }
            } else if targets.len() > 1 {
                "跨成员联动改造"
            } else {
                "单成员定向改造"
            },
            targets.len(),
            target_titles.join(" → ")
        ),
        &summary_details.join("\n"),
    );

    tx.commit().map_err(|e| e.to_string())?;
    let retired_sessions: Vec<RetiredSessionRef> = retired_map
        .into_iter()
        .map(|(session_id, project_hash)| RetiredSessionRef {
            session_id,
            project_hash,
        })
        .collect();
    Ok(ScheduleRevisionOutcome {
        revision: next_rev,
        starting_new_round,
        next_round_no,
        retired_sessions,
        created_task_ids,
    })
}

pub(crate) fn update_run_stage_conn(
    conn: &Connection,
    run_id: &str,
    status: Option<&str>,
    stage: &str,
) -> Result<(), String> {
    let now = now_ts();
    if let Some(st) = status {
        conn.execute(
            "UPDATE team_runs
             SET status = ?1, stage = ?2, revision = revision + 1, updated_at = ?3
             WHERE id = ?4",
            params![st, stage, now, run_id],
        )
        .map_err(|e| e.to_string())?;
    } else {
        conn.execute(
            "UPDATE team_runs
             SET stage = ?1, revision = revision + 1, updated_at = ?2
             WHERE id = ?3",
            params![stage, now, run_id],
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub(crate) fn update_run_interface_spec_conn(
    conn: &Connection,
    run_id: &str,
    stage: &str,
    interface_spec: &str,
) -> Result<(), String> {
    let now = now_ts();
    conn.execute(
        "UPDATE team_runs
         SET stage = ?1, interface_spec = ?2, revision = revision + 1, updated_at = ?3
         WHERE id = ?4",
        params![stage, interface_spec, now, run_id],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// 二期增量交付汇总时合并 `delivery_sql`：保留一期建表脚本，不直接覆写。
#[allow(dead_code)]
pub(crate) fn merge_delivery_sql(existing: &str, incoming: &str, timestamp: &str) -> String {
    let old = existing.trim();
    let new = incoming.trim();
    if old.is_empty() {
        return new.to_string();
    }
    if new.is_empty() || old == new || old.contains(new) {
        return old.to_string();
    }
    if new.contains(old) {
        return new.to_string();
    }
    format!("{old}\n\n-- === 增量改造 SQL（{timestamp}）===\n\n{new}")
}

#[allow(dead_code)]
pub(crate) fn update_run_delivery_conn(
    conn: &Connection,
    run_id: &str,
    status: &str,
    stage: &str,
    delivery_sql: &str,
    synthesis_report: &str,
) -> Result<(), String> {
    let now = now_ts();
    let finished = if matches!(status, "completed" | "failed" | "cancelled") {
        now.as_str()
    } else {
        ""
    };
    let existing_sql: String = conn
        .query_row(
            "SELECT delivery_sql FROM team_runs WHERE id = ?1",
            params![run_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?
        .unwrap_or_default();
    let merged_sql = merge_delivery_sql(&existing_sql, delivery_sql, &now);
    conn.execute(
        "UPDATE team_runs
         SET status = ?1, stage = ?2, delivery_sql = ?3, synthesis_report = ?4,
             revision = revision + 1, updated_at = ?5,
             finished_at = CASE WHEN ?6 != '' THEN ?6 ELSE finished_at END
         WHERE id = ?7",
        params![
            status,
            stage,
            merged_sql,
            synthesis_report,
            now,
            finished,
            run_id
        ],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// 完成当前期交付：持久化本期 `team_rounds` 完整快照，并按期号分段汇总各期 `delivery_sql` 更新至 `team_runs`。
pub(crate) fn finalize_round_delivery_conn(
    conn: &Connection,
    run_id: &str,
    status: &str,
    stage: &str,
    round: &TeamRound,
) -> Result<(), String> {
    let now = now_ts();
    let finished = if matches!(status, "completed" | "failed" | "cancelled") {
        now.as_str()
    } else {
        ""
    };
    let mut final_round = round.clone();
    final_round.status = status.to_string();
    final_round.stage = stage.to_string();
    if final_round.finished_at.trim().is_empty() && !finished.is_empty() {
        final_round.finished_at = finished.to_string();
    }
    upsert_round_conn(conn, run_id, &final_round)?;

    let all_rounds = load_rounds_for_run_conn(conn, run_id)?;
    let aggregated_sql = aggregate_rounds_delivery_sql(&all_rounds);
    let existing_sql: String = conn
        .query_row(
            "SELECT delivery_sql FROM team_runs WHERE id = ?1",
            params![run_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?
        .unwrap_or_default();
    let final_run_sql = if aggregated_sql.trim().is_empty() {
        existing_sql
    } else {
        aggregated_sql
    };

    conn.execute(
        "UPDATE team_runs
         SET status = ?1, stage = ?2, delivery_sql = ?3, synthesis_report = ?4,
             revision = revision + 1, updated_at = ?5,
             finished_at = CASE WHEN ?6 != '' THEN ?6 ELSE finished_at END
         WHERE id = ?7",
        params![
            status,
            stage,
            final_run_sql,
            final_round.synthesis_report,
            now,
            finished,
            run_id
        ],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// 认领子任务并生成全新 `attempt_id` 栅栏令牌。
pub(crate) fn claim_task_attempt_conn(
    conn: &Connection,
    task_id: &str,
    session_id: &str,
    project_hash: &str,
    status: &str,
) -> Result<(u32, String), String> {
    let cur = load_task_conn(conn, task_id)?.ok_or_else(|| format!("Task not found: {task_id}"))?;
    let next_attempt = cur.attempt.saturating_add(1);
    let attempt_id = new_team_id(&format!("att{next_attempt}"));
    let now = now_ts();
    let started = if cur.started_at.is_empty() {
        now.clone()
    } else {
        cur.started_at
    };
    conn.execute(
        "UPDATE team_tasks
         SET status = ?1, session_id = ?2, project_hash = ?3,
             attempt = ?4, attempt_id = ?5, started_at = ?6, active_started_at = ?7, updated_at = ?7
         WHERE id = ?8",
        params![
            status,
            session_id,
            project_hash,
            next_attempt as i64,
            attempt_id,
            started,
            now,
            task_id
        ],
    )
    .map_err(|e| e.to_string())?;
    conn.execute(
        "UPDATE team_runs SET revision = revision + 1, updated_at = ?1 WHERE id = ?2",
        params![now, cur.run_id],
    )
    .ok();
    Ok((next_attempt, attempt_id))
}

/// 带 `attempt_id` 栅栏校验的子任务状态写回：若后台已被取消、重试或新 attempt 接管，旧结果自动丢弃不污染。
#[allow(clippy::too_many_arguments)]
pub(crate) fn finish_task_fenced_conn(
    conn: &Connection,
    task_id: &str,
    expected_attempt_id: &str,
    status: &str,
    excerpt: &str,
    contract_summary: Option<&str>,
    verify_verdict: &str,
    verify_feedback: &str,
    repair_count: u32,
    touched_files: &[String],
    round_touched_files: &[String],
) -> Result<bool, String> {
    let now = now_ts();
    let is_terminal = matches!(status, "completed" | "failed" | "cancelled");
    let finished = if is_terminal { now.as_str() } else { "" };
    let clean_excerpt = truncate_chars_safe(excerpt, MAX_EXCERPT_CHARS);
    let files_json = serde_json::to_string(touched_files).unwrap_or_else(|_| "[]".into());
    let round_files_json =
        serde_json::to_string(round_touched_files).unwrap_or_else(|_| "[]".into());
    let cur_task_opt = load_task_conn(conn, task_id).ok().flatten();
    let (next_round_duration_secs, next_active_started_at) =
        if let Some(cur) = cur_task_opt.as_ref() {
            if is_terminal {
                let delta = if !cur.active_started_at.trim().is_empty() {
                    elapsed_secs_between(&cur.active_started_at, &now)
                } else {
                    0
                };
                (cur.round_duration_secs.saturating_add(delta), String::new())
            } else {
                (cur.round_duration_secs, cur.active_started_at.clone())
            }
        } else {
            (0u64, String::new())
        };
    let (next_desc, clear_revision) = if status == "completed" {
        if let Some(cur) = cur_task_opt.as_ref() {
            if !cur.revision_note.trim().is_empty() {
                let archive = format!(
                    "[已完成改造 {now}] {}",
                    truncate_chars_safe(&cur.revision_note, 400)
                );
                let combined = if cur.description.trim().is_empty() {
                    archive
                } else {
                    format!("{}\n{archive}", cur.description.trim_end())
                };
                (Some(truncate_chars_safe(&combined, 6000)), true)
            } else {
                (None, true)
            }
        } else {
            (None, false)
        }
    } else {
        (None, false)
    };
    let changed = if let Some(contract) = contract_summary {
        let clean_contract = truncate_chars_safe(contract, MAX_CONTRACT_CHARS);
        conn.execute(
            "UPDATE team_tasks
             SET status = ?1, last_output_excerpt = ?2, contract_summary = ?3,
                 verify_verdict = ?4, verify_feedback = ?5, repair_count = ?6,
                 touched_files_json = ?7, round_touched_files_json = ?14, updated_at = ?8,
                 finished_at = CASE WHEN ?9 != '' THEN ?9 ELSE finished_at END,
                 description = COALESCE(?12, description),
                 revision_note = CASE WHEN ?13 THEN '' ELSE revision_note END,
                 round_duration_secs = ?15, active_started_at = ?16
             WHERE id = ?10 AND attempt_id = ?11",
            params![
                status,
                clean_excerpt,
                clean_contract,
                verify_verdict,
                verify_feedback,
                repair_count as i64,
                files_json,
                now,
                finished,
                task_id,
                expected_attempt_id,
                next_desc,
                clear_revision,
                round_files_json,
                next_round_duration_secs as i64,
                next_active_started_at,
            ],
        )
        .map_err(|e| e.to_string())?
    } else {
        conn.execute(
            "UPDATE team_tasks
             SET status = ?1, last_output_excerpt = ?2,
                 verify_verdict = ?3, verify_feedback = ?4, repair_count = ?5,
                 touched_files_json = ?6, round_touched_files_json = ?13, updated_at = ?7,
                 finished_at = CASE WHEN ?8 != '' THEN ?8 ELSE finished_at END,
                 description = COALESCE(?11, description),
                 revision_note = CASE WHEN ?12 THEN '' ELSE revision_note END,
                 round_duration_secs = ?14, active_started_at = ?15
             WHERE id = ?9 AND attempt_id = ?10",
            params![
                status,
                clean_excerpt,
                verify_verdict,
                verify_feedback,
                repair_count as i64,
                files_json,
                now,
                finished,
                task_id,
                expected_attempt_id,
                next_desc,
                clear_revision,
                round_files_json,
                next_round_duration_secs as i64,
                next_active_started_at,
            ],
        )
        .map_err(|e| e.to_string())?
    };

    if changed > 0 {
        if let Ok(Some(t)) = load_task_conn(conn, task_id) {
            let _ = conn.execute(
                "UPDATE team_runs SET revision = revision + 1, updated_at = ?1 WHERE id = ?2",
                params![now, t.run_id],
            );
        }
    }
    Ok(changed > 0)
}

#[derive(Debug, Clone)]
pub(crate) struct QaReworkTarget {
    pub(crate) task_id: String,
    pub(crate) instructions: String,
}

/// 原子化将 QA 验收发现的缺陷精准路由回对应上游智能体（保留其原会话、目录与记忆体），并将 QA 节点置回待复测态。
/// 带 `expected_qa_attempt_id` 栅栏校验，防止旧尝试覆盖新状态。
#[allow(clippy::too_many_arguments)]
pub(crate) fn route_qa_rework_fenced_conn(
    conn: &mut Connection,
    run_id: &str,
    qa_task_id: &str,
    expected_qa_attempt_id: &str,
    next_qa_round: u32,
    max_repairs: u32,
    qa_output_excerpt: &str,
    qa_summary: &str,
    qa_touched_files: &[String],
    qa_round_touched_files: &[String],
    targets: &[QaReworkTarget],
) -> Result<bool, String> {
    if targets.is_empty() {
        return Ok(false);
    }
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    let Some(qa_cur) = load_task_conn(&tx, qa_task_id)? else {
        return Ok(false);
    };
    if qa_cur.run_id != run_id || qa_cur.attempt_id != expected_qa_attempt_id {
        return Ok(false);
    }

    let now = now_ts();
    let mut routed_labels: Vec<String> = Vec::new();
    let mut retest_lines: Vec<String> = Vec::new();

    for target in targets {
        let Some(up) = load_task_conn(&tx, &target.task_id)? else {
            continue;
        };
        if up.run_id != run_id || up.id == qa_task_id {
            continue;
        }
        if matches!(up.status.as_str(), "running" | "verifying") {
            continue;
        }
        let next_up_repair = up.repair_count.saturating_add(1);
        let target_feedback = format!(
            "【QA 验收打回（第 {next_qa_round}/{max_repairs} 轮）】{}\n{}",
            qa_summary.trim(),
            target.instructions.trim()
        );
        let target_rev_note = format!(
            "[QA 验收打回返工 · 第 {next_qa_round}/{max_repairs} 轮]\n验收结论：{}\n请仅修复以下归属你的缺陷并重新验证构建/测试；若接口或字段变更，请调用 `team_publish_contract` 更新契约：\n{}",
            qa_summary.trim(),
            target.instructions.trim()
        );
        tx.execute(
            "UPDATE team_tasks
             SET status = 'repairing', attempt_id = '', repair_count = ?1,
                 verify_verdict = 'qa_rework', verify_feedback = ?2,
                 revision_note = ?3, updated_at = ?4
             WHERE id = ?5 AND run_id = ?6",
            params![
                next_up_repair as i64,
                target_feedback,
                target_rev_note,
                now,
                up.id,
                run_id,
            ],
        )
        .map_err(|e| e.to_string())?;

        let short_tag = up
            .id
            .chars()
            .rev()
            .take(5)
            .collect::<String>()
            .chars()
            .rev()
            .collect::<String>();
        let label = if !up.project_name.trim().is_empty() {
            format!(
                "#{short_tag} {}（{}）",
                up.project_name.trim(),
                domain_badge_cn(&up.domain)
            )
        } else {
            format!(
                "#{short_tag} {}（{}）",
                truncate_chars_safe(&up.title, 24),
                domain_badge_cn(&up.domain)
            )
        };
        routed_labels.push(label.clone());
        retest_lines.push(format!(
            "- {label} [{}]: {}",
            up.id,
            truncate_chars_safe(target.instructions.trim(), 320)
        ));

        let _ = append_event_conn(
            &tx,
            run_id,
            "task_qa_rework_routed",
            &up.id,
            "verifier",
            &format!(
                "验收侦探发现缺陷，已打回「{}」原会话返工修复（第 {next_qa_round}/{max_repairs} 轮）",
                up.title
            ),
            target.instructions.trim(),
        );
    }

    if routed_labels.is_empty() {
        return Ok(false);
    }

    let clean_excerpt = truncate_chars_safe(qa_output_excerpt, MAX_EXCERPT_CHARS);
    let files_json = serde_json::to_string(qa_touched_files).unwrap_or_else(|_| "[]".into());
    let round_files_json =
        serde_json::to_string(qa_round_touched_files).unwrap_or_else(|_| "[]".into());
    let qa_feedback = format!(
        "QA 验收发现上游缺陷，已定向打回 {} 返工修复（第 {next_qa_round}/{max_repairs} 轮），待修复完成后自动复测。\n验收摘要：{}",
        routed_labels.join("、"),
        qa_summary.trim()
    );
    let qa_retest_note = format!(
        "上轮 QA 验收结论：{}\n已打回以下上游成员返工修复，请逐项复测确认缺陷清零且无回归：\n{}",
        qa_summary.trim(),
        retest_lines.join("\n")
    );

    let qa_delta = if !qa_cur.active_started_at.trim().is_empty() {
        elapsed_secs_between(&qa_cur.active_started_at, &now)
    } else {
        0
    };
    let next_qa_duration_secs = qa_cur.round_duration_secs.saturating_add(qa_delta);

    let changed = tx
        .execute(
            "UPDATE team_tasks
             SET status = 'pending', attempt_id = '', repair_count = ?1,
                 last_output_excerpt = ?2, verify_verdict = 'routed_rework',
                 verify_feedback = ?3, revision_note = ?4,
                 touched_files_json = ?5, round_touched_files_json = ?6,
                 round_duration_secs = ?10, active_started_at = '', updated_at = ?7
             WHERE id = ?8 AND attempt_id = ?9",
            params![
                next_qa_round as i64,
                clean_excerpt,
                qa_feedback,
                qa_retest_note,
                files_json,
                round_files_json,
                now,
                qa_task_id,
                expected_qa_attempt_id,
                next_qa_duration_secs as i64,
            ],
        )
        .map_err(|e| e.to_string())?;

    if changed == 0 {
        return Ok(false);
    }

    let _ = append_event_conn(
        &tx,
        run_id,
        "task_qa_rework_routed",
        qa_task_id,
        "verifier",
        &format!(
            "QA 验收未通过（第 {next_qa_round}/{max_repairs} 轮），已回流至 {} 返工，完成后自动复测",
            routed_labels.join("、")
        ),
        &qa_retest_note,
    );
    let _ = tx.execute(
        "UPDATE team_runs SET revision = revision + 1, updated_at = ?1 WHERE id = ?2",
        params![now, run_id],
    );
    tx.commit().map_err(|e| e.to_string())?;
    Ok(true)
}

/// 当 QA 复测通过后，将此前等待复测（`verify_verdict = 'retest'`）的上游返工成员统一升级为 `passed`。
pub(crate) fn promote_retest_ancestors_passed_conn(
    conn: &Connection,
    run_id: &str,
    ancestor_ids: &[String],
    qa_summary: &str,
) -> Result<usize, String> {
    if ancestor_ids.is_empty() {
        return Ok(0);
    }
    let now = now_ts();
    let feedback = if qa_summary.trim().is_empty() {
        "QA 复测通过".to_string()
    } else {
        format!(
            "QA 复测通过：{}",
            truncate_chars_safe(qa_summary.trim(), 240)
        )
    };
    let mut total = 0usize;
    for id in ancestor_ids {
        let changed = conn
            .execute(
                "UPDATE team_tasks
                 SET verify_verdict = 'passed', verify_feedback = ?1, updated_at = ?2
                 WHERE run_id = ?3 AND id = ?4 AND status = 'completed' AND verify_verdict = 'retest'",
                params![feedback, now, run_id, id],
            )
            .map_err(|e| e.to_string())?;
        total += changed;
    }
    if total > 0 {
        let _ = conn.execute(
            "UPDATE team_runs SET revision = revision + 1, updated_at = ?1 WHERE id = ?2",
            params![now, run_id],
        );
    }
    Ok(total)
}

pub(crate) fn set_task_status_fenced_conn(
    conn: &Connection,
    task_id: &str,
    expected_attempt_id: &str,
    status: &str,
) -> Result<bool, String> {
    let now = now_ts();
    let changed = conn
        .execute(
            "UPDATE team_tasks SET status = ?1, updated_at = ?2 WHERE id = ?3 AND attempt_id = ?4",
            params![status, now, task_id, expected_attempt_id],
        )
        .map_err(|e| e.to_string())?;
    Ok(changed > 0)
}

pub(crate) fn upsert_contract_conn(
    conn: &Connection,
    run_id: &str,
    from_task_id: &str,
    domain: &str,
    title: &str,
    schema_or_api: &str,
    notes: &str,
) -> Result<TeamContract, String> {
    let now = now_ts();
    let clean_schema = truncate_chars_safe(schema_or_api, MAX_CONTRACT_CHARS);
    let clean_notes = truncate_chars_safe(notes, 1200);
    let existing_id: Option<String> = conn
        .query_row(
            "SELECT id FROM team_contracts WHERE run_id = ?1 AND from_task_id = ?2",
            params![run_id, from_task_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    let id = existing_id.unwrap_or_else(|| new_team_id("ctr"));
    let norm_domain = normalize_domain(domain);

    conn.execute(
        "INSERT INTO team_contracts (id, run_id, from_task_id, domain, title, schema_or_api, notes, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(id) DO UPDATE SET
             domain = excluded.domain,
             title = excluded.title,
             schema_or_api = excluded.schema_or_api,
             notes = excluded.notes,
             created_at = excluded.created_at",
        params![
            id,
            run_id,
            from_task_id,
            norm_domain,
            title.trim(),
            clean_schema,
            clean_notes,
            now
        ],
    )
    .map_err(|e| e.to_string())?;

    conn.execute(
        "UPDATE team_tasks SET contract_summary = ?1, updated_at = ?2 WHERE id = ?3",
        params![
            format!("【{}】\n{}", title.trim(), clean_schema),
            now,
            from_task_id
        ],
    )
    .ok();
    conn.execute(
        "UPDATE team_runs SET revision = revision + 1, updated_at = ?1 WHERE id = ?2",
        params![now, run_id],
    )
    .ok();

    Ok(TeamContract {
        id,
        run_id: run_id.to_string(),
        from_task_id: from_task_id.to_string(),
        domain: norm_domain,
        title: title.trim().to_string(),
        schema_or_api: clean_schema,
        notes: clean_notes,
        created_at: now,
    })
}

pub(crate) fn append_event_conn(
    conn: &Connection,
    run_id: &str,
    kind: &str,
    task_id: &str,
    actor: &str,
    summary: &str,
    detail: &str,
) -> Result<i64, String> {
    let now = now_ts();
    let clean_detail = truncate_chars_safe(detail, 2400);
    conn.execute(
        "INSERT INTO team_events (run_id, ts, kind, task_id, actor, summary, detail)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            run_id,
            now,
            kind,
            task_id,
            actor,
            summary.trim(),
            clean_detail
        ],
    )
    .map_err(|e| e.to_string())?;
    Ok(conn.last_insert_rowid())
}

pub(crate) fn delete_run_conn(conn: &mut Connection, run_id: &str) -> Result<(), String> {
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    tx.execute("DELETE FROM team_rounds WHERE run_id = ?1", params![run_id])
        .map_err(|e| e.to_string())?;
    tx.execute("DELETE FROM team_events WHERE run_id = ?1", params![run_id])
        .map_err(|e| e.to_string())?;
    tx.execute(
        "DELETE FROM team_contracts WHERE run_id = ?1",
        params![run_id],
    )
    .map_err(|e| e.to_string())?;
    tx.execute("DELETE FROM team_tasks WHERE run_id = ?1", params![run_id])
        .map_err(|e| e.to_string())?;
    tx.execute("DELETE FROM team_runs WHERE id = ?1", params![run_id])
        .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(())
}
