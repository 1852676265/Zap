//! `zap-agent-teams` RPC 路由分发器（对接 `POST /api/plugins-rpc/zap-agent-teams`，动作前缀 `teams:*`）。

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::prompts::{get_prompt_meta, list_prompt_metas, preview_role_prompt};
use super::store::RunDraftExtras;
use super::types::TeamRun;

use serde::Deserialize;
use serde_json::{json, Value};

use crate::host::{HostProjectInfo, TeamHost};

use super::lead_jobs::{
    cancel_lead_analysis_job, cancel_lead_analysis_jobs_for_run, create_lead_analysis_job,
    get_latest_lead_analysis_by_scope, get_lead_analysis_job, list_lead_analysis_jobs,
    list_lead_analysis_jobs_for_run,
};
use super::planner::{
    analyze_new_run_with_lead, analyze_new_run_with_lead_observed, convert_triage_to_pipeline,
    create_pending_pipeline_run, create_run_from_analyzed_plan, plan_incremental_tasks,
    plan_incremental_tasks_observed, plan_revision_impact, plan_revision_impact_observed,
    plan_team_run, AnalyzeNewRunRequest, IncrementalCandidate, NewRunAnalysisResult,
    RevisionPlanDraftNewMember, RevisionPlanProjectHint, RevisionPlanRequest,
};
use super::runner::{
    append_tasks_and_dispatch, cancel_team_run, dispatch_member_revision, is_run_executing,
    pause_team_run, refresh_round_delivery_sql, retry_single_task, revise_design_phase,
    send_member_note, start_design_phase, start_or_resume_run, start_sql_design_phase,
    sync_task_from_native_session,
};
use super::store::{
    append_event_conn, confirm_sql_to_team_binding_conn, delete_custom_project_conn,
    delete_role_preset_conn, delete_run_conn, list_runs_conn, load_config_conn,
    load_contracts_for_run_conn, load_custom_projects_conn, load_role_presets_conn,
    load_round_conn, load_run_conn, load_run_detail_conn, load_task_statuses_by_run_conn,
    load_tasks_for_run_conn, reset_run_to_team_binding_conn, save_config_conn,
    transition_run_stage_conn, update_run_design_texts_conn, update_run_draft_cas_conn,
    update_run_lead_agent_conn, upsert_custom_project_conn, upsert_role_preset_conn,
    with_team_store, RevisionRoundOptions, RevisionTaskTarget,
};
use super::types::{
    clean_path_str, compute_and_assign_waves, new_team_id, normalize_domain, now_ts,
    path_to_clean_str, PlanClarificationItem, RoleBindingPreset, TeamGlobalConfig, TeamImage,
    TeamProjectPreset, TeamTask,
};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SaveDraftPayload {
    run_id: String,
    #[serde(default)]
    expected_revision: Option<u64>,
    #[serde(default)]
    title: String,
    #[serde(default = "default_true")]
    auto_verify: bool,
    #[serde(default = "default_two")]
    max_repairs: u32,
    #[serde(default)]
    lead_model: String,
    #[serde(default)]
    lead_agent_id: Option<String>,
    #[serde(default)]
    requires_db: Option<bool>,
    #[serde(default)]
    execution_plan: Option<String>,
    #[serde(default)]
    sql_schema_draft: Option<String>,
    #[serde(default)]
    interface_spec: Option<String>,
    #[serde(default)]
    tasks: Vec<TeamTask>,
    #[serde(default)]
    sql_working_dir: Option<String>,
    #[serde(default)]
    sql_agent_id: Option<String>,
    #[serde(default)]
    sql_model: Option<String>,
    #[serde(default)]
    prompt_overrides: Option<BTreeMap<String, String>>,
    #[serde(default)]
    clarifications: Option<Vec<PlanClarificationItem>>,
}

fn default_true() -> bool {
    true
}

fn default_two() -> u32 {
    2
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReviseMemberTargetPayload {
    task_id: String,
    note: String,
    #[serde(default)]
    agent_id: Option<String>,
    #[serde(default)]
    images: Vec<TeamImage>,
    #[serde(default)]
    replace_images: bool,
    #[serde(default)]
    extra_depends_on: Vec<String>,
}

fn parse_selected_projects_from_payload(payload: &Value) -> Vec<TeamProjectPreset> {
    payload
        .get("selectedProjects")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .enumerate()
                .filter_map(|(idx, item)| {
                    let wd = item
                        .get("workingDir")
                        .and_then(|v| v.as_str())
                        .map(clean_path_str)
                        .unwrap_or_default();
                    if wd.is_empty() {
                        return None;
                    }
                    let dom = item
                        .get("domain")
                        .and_then(|v| v.as_str())
                        .unwrap_or("backend");
                    let name = item
                        .get("name")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| {
                            Path::new(&wd)
                                .file_name()
                                .map(|n| n.to_string_lossy().to_string())
                                .unwrap_or_else(|| wd.clone())
                        });
                    let agent_id = item
                        .get("agentId")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("none")
                        .to_string();
                    Some(TeamProjectPreset {
                        id: format!("sel_{}", idx + 1),
                        name,
                        domain: normalize_domain(dom),
                        working_dir: wd,
                        agent_id,
                        avatar_id: String::new(),
                        model: String::new(),
                        notes: String::new(),
                        sort_order: idx,
                        updated_at: String::new(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

pub async fn handle_rpc(
    host: Arc<dyn TeamHost>,
    action: &str,
    payload: Value,
) -> Result<Value, String> {
    dispatch_rpc(host, action, payload).await
}

async fn dispatch_rpc(
    host: Arc<dyn TeamHost>,
    action: &str,
    payload: Value,
) -> Result<Value, String> {
    let current_wd = host.current_working_dir().await;

    match action {
        "teams:bootstrap" => {
            let wd_str = path_to_clean_str(&current_wd);
            let host_for_init = Arc::clone(&host);
            let wd_str_spawn = wd_str.clone();
            let current_wd_spawn = current_wd.clone();
            tokio::task::spawn_blocking(move || {
                let (cfg, presets, custom_projects, runs, status_map) = with_team_store(|s| {
                    let runs = list_runs_conn(&s.conn, 60)?;
                    let run_ids: Vec<String> = runs.iter().map(|r| r.id.clone()).collect();
                    let status_map = load_task_statuses_by_run_conn(&s.conn, &run_ids)?;
                    Ok::<_, String>((
                        load_config_conn(&s.conn),
                        load_role_presets_conn(&s.conn)?,
                        load_custom_projects_conn(&s.conn)?,
                        runs,
                        status_map,
                    ))
                })?;

                let agents = zap_neural_memory::list_neural_agents().unwrap_or_default();
                let mut projects = host_for_init.list_projects();
                if !wd_str_spawn.is_empty()
                    && !projects
                        .iter()
                        .any(|p| path_to_clean_str(&p.working_dir) == wd_str_spawn)
                {
                    let name = current_wd_spawn
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "current".to_string());
                    projects.insert(
                        0,
                        HostProjectInfo {
                            hash: host_for_init.hash_path(&current_wd_spawn),
                            name,
                            working_dir: current_wd_spawn.clone(),
                            session_count: 0,
                        },
                    );
                }

                let project_items: Vec<Value> = projects
                    .into_iter()
                    .map(|p| {
                        json!({
                            "hash": p.hash,
                            "name": p.name,
                            "workingDir": path_to_clean_str(&p.working_dir),
                            "sessionCount": p.session_count,
                        })
                    })
                    .collect();

                let (default_model, raw_models) = host_for_init.list_models();
                let model_items: Vec<Value> = raw_models
                    .into_iter()
                    .map(|p| {
                        json!({
                            "name": p.name,
                            "model": p.model,
                            "isDefault": p.is_default,
                        })
                    })
                    .collect();

                let (runs_json, active_count) = enrich_runs_json(runs, &status_map);

                Ok(json!({
                    "success": true,
                    "currentWorkingDir": wd_str,
                    "config": cfg,
                    "presets": presets,
                    "customProjects": custom_projects,
                    "agents": agents,
                    "projects": project_items,
                    "defaultModel": default_model,
                    "models": model_items,
                    "runs": runs_json,
                    "activeRunCount": active_count,
                }))
            })
            .await
            .map_err(|e| e.to_string())?
        }

        "teams:list_dirs" => {
            let raw_path = payload
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let base = if raw_path.is_empty() {
                current_wd
            } else {
                PathBuf::from(&raw_path)
            };
            tokio::task::spawn_blocking(move || list_subdirectories(&base))
                .await
                .map_err(|e| e.to_string())?
        }

        "teams:analyze_new_run" => {
            let req = parse_analyze_new_run_request(&payload);
            let analysis = analyze_new_run_with_lead(&host, &req, &current_wd).await?;
            Ok(json!({
                "success": true,
                "analysis": analysis,
            }))
        }

        "teams:plan" => {
            let goal = payload
                .get("goal")
                .or_else(|| payload.get("userGoal"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let mode = payload
                .get("mode")
                .and_then(|v| v.as_str())
                .unwrap_or("pipeline");
            let lead_model = payload
                .get("leadModel")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty());
            let lead_agent_id = payload
                .get("leadAgentId")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let sql_agent_id = payload
                .get("sqlAgentId")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let selected_projects = parse_selected_projects_from_payload(&payload);
            let images: Vec<TeamImage> = payload
                .get("images")
                .cloned()
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default();
            let analyzed_plan: Option<NewRunAnalysisResult> = payload
                .get("analyzedPlan")
                .filter(|v| v.is_object())
                .cloned()
                .map(serde_json::from_value)
                .transpose()
                .map_err(|e| format!("已确认的主控分析结果格式无效: {e}"))?;

            let overrides = parse_prompt_map(&payload, "promptOverrides")?.unwrap_or_default();
            if let Some(analyzed) = analyzed_plan {
                let detail = create_run_from_analyzed_plan(
                    host.as_ref(),
                    goal,
                    mode,
                    lead_model,
                    lead_agent_id,
                    sql_agent_id,
                    &selected_projects,
                    images,
                    overrides,
                    analyzed,
                )
                .await?;
                Ok(json!({
                    "success": true,
                    "detail": detail,
                    "isExecuting": false,
                }))
            } else if mode.trim().eq_ignore_ascii_case("triage") {
                let detail = plan_team_run(
                    &host,
                    goal,
                    mode,
                    lead_model,
                    lead_agent_id,
                    &current_wd,
                    Some(&selected_projects),
                    None,
                    None,
                    images,
                    overrides,
                )
                .await?;
                Ok(json!({
                    "success": true,
                    "detail": detail,
                    "isExecuting": false,
                }))
            } else {
                let detail = create_pending_pipeline_run(
                    host.as_ref(),
                    goal,
                    lead_model,
                    lead_agent_id,
                    sql_agent_id,
                    &selected_projects,
                    None,
                    images,
                    overrides,
                )
                .await?;
                start_design_phase(host, detail.run.id.clone(), current_wd).await;
                Ok(json!({
                    "success": true,
                    "detail": detail,
                    "isExecuting": true,
                }))
            }
        }

        "teams:revise_design" => {
            let run_id = payload
                .get("runId")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let feedback = payload
                .get("feedback")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if run_id.is_empty() {
                return Err("缺少 runId".to_string());
            }
            save_design_payload(host.as_ref(), &payload, &run_id).await?;
            revise_design_phase(host, run_id.clone(), feedback, current_wd).await?;
            let detail = tokio::task::spawn_blocking(move || {
                with_team_store(|s| load_run_detail_conn(&s.conn, &run_id, 0))
            })
            .await
            .map_err(|e| e.to_string())??;
            Ok(json!({
                "success": true,
                "detail": detail,
                "isExecuting": true,
            }))
        }

        "teams:triage_to_pipeline" => {
            let triage_id = payload
                .get("triageRunId")
                .or_else(|| payload.get("runId"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let detail = convert_triage_to_pipeline(host.as_ref(), triage_id).await?;
            start_design_phase(host, detail.run.id.clone(), current_wd).await;
            Ok(json!({
                "success": true,
                "detail": detail,
                "isExecuting": true,
            }))
        }

        "teams:get_run" => {
            let run_id = payload
                .get("runId")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let after_seq = payload
                .get("afterSeq")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let live = is_run_executing(&run_id);
            let lead_jobs = list_lead_analysis_jobs_for_run(&run_id);
            let detail = tokio::task::spawn_blocking(move || {
                with_team_store(|s| load_run_detail_conn(&s.conn, &run_id, after_seq))
            })
            .await
            .map_err(|e| e.to_string())??
            .ok_or_else(|| "未找到指定的团队任务".to_string())?;

            Ok(json!({
                "success": true,
                "detail": detail,
                "isExecuting": live,
                "leadJobs": lead_jobs,
            }))
        }

        "teams:list_runs" => {
            let (runs, status_map) = tokio::task::spawn_blocking(|| {
                with_team_store(|s| {
                    let runs = list_runs_conn(&s.conn, 80)?;
                    let run_ids: Vec<String> = runs.iter().map(|r| r.id.clone()).collect();
                    let status_map = load_task_statuses_by_run_conn(&s.conn, &run_ids)?;
                    Ok::<_, String>((runs, status_map))
                })
            })
            .await
            .map_err(|e| e.to_string())??;
            let (list, active_count) = enrich_runs_json(runs, &status_map);
            Ok(json!({
                "success": true,
                "runs": list,
                "activeRunCount": active_count,
            }))
        }

        "teams:save_draft" => {
            let parsed: SaveDraftPayload =
                serde_json::from_value(payload).map_err(|e| format!("参数格式无效: {e}"))?;
            let detail = save_draft_internal(host.as_ref(), parsed).await?;
            Ok(json!({
                "success": true,
                "detail": detail,
                "isExecuting": is_run_executing(&detail.run.id),
            }))
        }

        "teams:start_sql_design" => {
            let run_id = payload
                .get("runId")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if run_id.is_empty() {
                return Err("缺少 runId".to_string());
            }
            let sql_override = {
                let wd = optional_string(&payload, "sqlWorkingDir")?
                    .map(|v| clean_path_str(&v))
                    .unwrap_or_default();
                let aid = optional_string(&payload, "sqlAgentId")?.unwrap_or_default();
                let mdl = optional_string(&payload, "sqlModel")?.unwrap_or_default();
                if !wd.is_empty() || !aid.is_empty() || !mdl.is_empty() {
                    Some((wd, aid, mdl))
                } else {
                    None
                }
            };
            save_design_payload(host.as_ref(), &payload, &run_id).await?;
            start_sql_design_phase(host, &run_id, current_wd, sql_override).await?;
            let rid_q = run_id.clone();
            let (detail, presets) = tokio::task::spawn_blocking(move || {
                with_team_store(|s| {
                    Ok::<_, String>((
                        load_run_detail_conn(&s.conn, &rid_q, 0)?,
                        load_role_presets_conn(&s.conn)?,
                    ))
                })
            })
            .await
            .map_err(|e| e.to_string())??;
            Ok(json!({
                "success": true,
                "detail": detail,
                "presets": presets,
                "isExecuting": true,
            }))
        }

        "teams:confirm_sql" => {
            let run_id = payload
                .get("runId")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if run_id.is_empty() {
                return Err("缺少 runId".to_string());
            }
            if is_run_executing(&run_id) {
                return Err("当前任务正在生成或执行中，请稍候".to_string());
            }
            let ep = payload
                .get("executionPlan")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let sql_draft = payload
                .get("sqlSchemaDraft")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let detail = tokio::task::spawn_blocking(move || {
                with_team_store(|s| {
                    confirm_sql_to_team_binding_conn(
                        &s.conn,
                        &run_id,
                        ep.as_deref(),
                        sql_draft.as_deref(),
                    )?;
                    let _ = append_event_conn(
                        &s.conn,
                        &run_id,
                        "sql_confirmed",
                        "",
                        "user",
                        "用户已确认数据库表结构定稿，进入开发智能体与项目目录配置阶段。",
                        "",
                    );
                    load_run_detail_conn(&s.conn, &run_id, 0)
                })
            })
            .await
            .map_err(|e| e.to_string())??;
            Ok(json!({
                "success": true,
                "detail": detail,
                "isExecuting": false,
            }))
        }

        "teams:skip_sql" => {
            let run_id = payload
                .get("runId")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if run_id.is_empty() {
                return Err("缺少 runId".to_string());
            }
            if is_run_executing(&run_id) {
                return Err("当前任务正在生成或执行中，请稍候".to_string());
            }
            let detail = tokio::task::spawn_blocking(move || {
                with_team_store(|s| {
                    transition_run_stage_conn(
                        &s.conn,
                        &run_id,
                        "draft",
                        "team_binding",
                        Some(false),
                    )?;
                    let _ = append_event_conn(
                        &s.conn,
                        &run_id,
                        "sql_skipped",
                        "",
                        "user",
                        "用户选择本次不新建/修改表结构，直接进入研发团队配置阶段。",
                        "",
                    );
                    load_run_detail_conn(&s.conn, &run_id, 0)
                })
            })
            .await
            .map_err(|e| e.to_string())??;
            Ok(json!({
                "success": true,
                "detail": detail,
                "isExecuting": false,
            }))
        }

        "teams:back_to_sql" => {
            let run_id = payload
                .get("runId")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if run_id.is_empty() {
                return Err("缺少 runId".to_string());
            }
            if is_run_executing(&run_id) {
                return Err("任务正在执行中，请先暂停后再调整 SQL".to_string());
            }
            let target_req = payload
                .get("targetStage")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let detail = tokio::task::spawn_blocking(move || {
                with_team_store(|s| {
                    let cur = load_run_conn(&s.conn, &run_id)?
                        .ok_or_else(|| format!("未找到任务: {run_id}"))?;
                    let target = match target_req.as_str() {
                        "sql_binding" => "sql_binding",
                        "awaiting_approval" => "awaiting_approval",
                        _ => {
                            if cur.sql_schema_draft.trim().is_empty() {
                                "sql_binding"
                            } else {
                                "awaiting_approval"
                            }
                        }
                    };
                    transition_run_stage_conn(&s.conn, &run_id, "draft", target, Some(true))?;
                    load_run_detail_conn(&s.conn, &run_id, 0)
                })
            })
            .await
            .map_err(|e| e.to_string())??;
            Ok(json!({
                "success": true,
                "detail": detail,
                "isExecuting": false,
            }))
        }

        "teams:start" | "teams:approve_and_start" => {
            let run_id = payload
                .get("runId")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if run_id.is_empty() {
                return Err("缺少 runId".to_string());
            }
            if payload.get("tasks").is_some() {
                let parsed: SaveDraftPayload =
                    serde_json::from_value(payload).map_err(|e| format!("任务参数无效: {e}"))?;
                let _ = save_draft_internal(host.as_ref(), parsed).await?;
            } else if let Some(lead_aid) = optional_string(&payload, "leadAgentId")? {
                let rid_aid = run_id.clone();
                tokio::task::spawn_blocking(move || {
                    with_team_store(|s| update_run_lead_agent_conn(&s.conn, &rid_aid, &lead_aid))
                })
                .await
                .map_err(|e| e.to_string())??;
            }
            start_or_resume_run(host, &run_id).await?;
            let rid_q = run_id.clone();
            let detail = tokio::task::spawn_blocking(move || {
                with_team_store(|s| load_run_detail_conn(&s.conn, &rid_q, 0))
            })
            .await
            .map_err(|e| e.to_string())??;
            Ok(json!({
                "success": true,
                "detail": detail,
                "isExecuting": true,
            }))
        }

        "teams:pause" => {
            let run_id = payload
                .get("runId")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            pause_team_run(&host, &run_id).await?;
            let detail = tokio::task::spawn_blocking(move || {
                with_team_store(|s| load_run_detail_conn(&s.conn, &run_id, 0))
            })
            .await
            .map_err(|e| e.to_string())??;
            Ok(json!({
                "success": true,
                "detail": detail,
                "isExecuting": false,
            }))
        }

        "teams:cancel" => {
            let run_id = payload
                .get("runId")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            cancel_team_run(&host, &run_id).await?;
            let detail = tokio::task::spawn_blocking(move || {
                with_team_store(|s| load_run_detail_conn(&s.conn, &run_id, 0))
            })
            .await
            .map_err(|e| e.to_string())??;
            Ok(json!({
                "success": true,
                "detail": detail,
                "isExecuting": false,
            }))
        }

        "teams:retry_task" => {
            let run_id = payload
                .get("runId")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let task_id = payload
                .get("taskId")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let fresh_session = payload
                .get("freshSession")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            retry_single_task(host, &run_id, &task_id, fresh_session).await?;
            let detail = tokio::task::spawn_blocking(move || {
                with_team_store(|s| load_run_detail_conn(&s.conn, &run_id, 0))
            })
            .await
            .map_err(|e| e.to_string())??;
            Ok(json!({
                "success": true,
                "detail": detail,
                "isExecuting": true,
                "freshSession": fresh_session,
            }))
        }

        "teams:sync_task_session" => {
            let run_id = payload
                .get("runId")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let task_id = payload
                .get("taskId")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let mode = payload
                .get("mode")
                .and_then(|v| v.as_str())
                .unwrap_or("verify")
                .trim()
                .to_ascii_lowercase();
            let accept_without_verify = matches!(mode.as_str(), "accept" | "force" | "direct");
            let outcome =
                sync_task_from_native_session(host, &run_id, &task_id, accept_without_verify)
                    .await?;
            let rid_q = run_id.clone();
            let detail = tokio::task::spawn_blocking(move || {
                with_team_store(|s| load_run_detail_conn(&s.conn, &rid_q, 0))
            })
            .await
            .map_err(|e| e.to_string())??;
            let live = is_run_executing(&run_id);
            Ok(json!({
                "success": true,
                "detail": detail,
                "isExecuting": live,
                "syncedStatus": outcome.synced_status,
                "verifyVerdict": outcome.verify_verdict,
                "verifySummary": outcome.verify_summary,
                "resumedPipeline": outcome.resumed_pipeline,
            }))
        }

        "teams:refresh_round_sql" => {
            let run_id = payload
                .get("runId")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let round_no = payload
                .get("roundNo")
                .and_then(|v| v.as_u64())
                .map(|n| n as u32);
            let round_sql = refresh_round_delivery_sql(&run_id, round_no).await?;
            let rid_q = run_id.clone();
            let detail = tokio::task::spawn_blocking(move || {
                with_team_store(|s| load_run_detail_conn(&s.conn, &rid_q, 0))
            })
            .await
            .map_err(|e| e.to_string())??;
            Ok(json!({
                "success": true,
                "detail": detail,
                "roundDeliverySql": round_sql,
            }))
        }

        "teams:delete_run" => {
            let run_id = payload
                .get("runId")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            cancel_lead_analysis_jobs_for_run(&run_id);
            if is_run_executing(&run_id) {
                let _ = cancel_team_run(&host, &run_id).await;
            }
            tokio::task::spawn_blocking(move || {
                with_team_store(|s| delete_run_conn(&mut s.conn, &run_id))
            })
            .await
            .map_err(|e| e.to_string())??;
            Ok(json!({ "success": true }))
        }

        "teams:list_prompts" => {
            let run_id = optional_string(&payload, "runId")?;
            let result = tokio::task::spawn_blocking(move || {
                with_team_store(|s| {
                    let overrides = match run_id {
                        Some(id) => {
                            load_run_conn(&s.conn, &id)?
                                .ok_or_else(|| format!("未找到任务: {id}"))?
                                .prompt_overrides
                        }
                        None => BTreeMap::new(),
                    };
                    Ok(json!({"success": true, "templates": list_prompt_metas(),
                    "globalTemplates": load_config_conn(&s.conn).prompt_templates,
                    "runOverrides": overrides}))
                })
            })
            .await
            .map_err(|e| e.to_string())??;
            Ok(result)
        }

        "teams:preview_prompt" => {
            let template_id = optional_string(&payload, "templateId")?
                .ok_or_else(|| "缺少 templateId".to_string())?;
            validate_template_id(&template_id)?;
            let run_id = optional_string(&payload, "runId")?;
            let task_id = optional_string(&payload, "taskId")?;
            let draft_template = optional_string(&payload, "draftTemplate")?;
            let working_dir = optional_string(&payload, "workingDir")?;
            let feedback = optional_string(&payload, "feedback")?;
            let run_draft: Option<TeamRun> = payload
                .get("runDraft")
                .cloned()
                .map(serde_json::from_value)
                .transpose()
                .map_err(|e| format!("任务草稿格式无效: {e}"))?;
            let tasks_draft: Option<Vec<TeamTask>> = payload
                .get("tasksDraft")
                .cloned()
                .map(serde_json::from_value)
                .transpose()
                .map_err(|e| format!("成员草稿格式无效: {e}"))?;
            let wd = path_to_clean_str(&current_wd);
            let preview = tokio::task::spawn_blocking(move || {
                with_team_store(|s| {
                    let effective_id = run_id
                        .as_deref()
                        .or_else(|| run_draft.as_ref().map(|r| r.id.as_str()))
                        .filter(|id| !id.trim().is_empty());
                    let stored = match effective_id {
                        Some(id) => Some(
                            load_run_detail_conn(&s.conn, id, 0)?
                                .ok_or_else(|| format!("未找到任务: {id}"))?,
                        ),
                        None => None,
                    };
                    if let (Some(id), Some(draft)) = (run_id.as_deref(), run_draft.as_ref()) {
                        if id != draft.id {
                            return Err("任务草稿与 runId 不匹配".to_string());
                        }
                    }
                    let run = run_draft
                        .as_ref()
                        .or_else(|| stored.as_ref().map(|d| &d.run));
                    if let Some(r) = run {
                        validate_prompt_map(&r.prompt_overrides)?;
                    }
                    let tasks = tasks_draft
                        .as_deref()
                        .or_else(|| stored.as_ref().map(|d| d.tasks.as_slice()))
                        .unwrap_or(&[]);
                    let mut ids = HashSet::new();
                    for task in tasks {
                        if run.map(|r| r.id.as_str()) != Some(task.run_id.as_str())
                            || !ids.insert(&task.id)
                        {
                            return Err("成员草稿与任务不匹配或成员 ID 重复".to_string());
                        }
                    }
                    let target = match task_id.as_deref() {
                        Some(id) => Some(
                            tasks
                                .iter()
                                .find(|t| t.id == id)
                                .ok_or_else(|| format!("未找到本任务成员: {id}"))?,
                        ),
                        None => None,
                    };
                    let (base_id, domain) = template_id
                        .split_once(':')
                        .map(|(a, b)| (a, Some(b)))
                        .unwrap_or((template_id.as_str(), None));
                    let cfg = load_config_conn(&s.conn);
                    let globals = cfg.prompt_templates;
                    preview_role_prompt(
                        base_id,
                        domain,
                        run,
                        tasks,
                        target,
                        stored
                            .as_ref()
                            .map(|d| d.contracts.as_slice())
                            .unwrap_or(&[]),
                        &load_custom_projects_conn(&s.conn)?,
                        &globals,
                        draft_template.as_deref(),
                        working_dir.as_deref(),
                        feedback.as_deref(),
                        &wd,
                        cfg.compact_prompts,
                    )
                })
            })
            .await
            .map_err(|e| e.to_string())??;
            Ok(json!({"success": true, "preview": preview}))
        }

        "teams:save_config" | "teams:save_prompt_templates" => {
            let templates = parse_prompt_map(&payload, "promptTemplates")?;
            if action == "teams:save_prompt_templates" && templates.is_none() {
                return Err("缺少 promptTemplates".to_string());
            }
            let has_compact = payload.get("compactPrompts").is_some();
            let has_default_model = payload.get("defaultModel").is_some();
            let has_default_lead_agent = payload.get("defaultLeadAgentId").is_some();
            let mut cfg: TeamGlobalConfig =
                serde_json::from_value(payload).map_err(|e| format!("配置格式错误: {e}"))?;
            let templates_only = action == "teams:save_prompt_templates";
            let saved = tokio::task::spawn_blocking(move || {
                with_team_store(|s| {
                    let old = load_config_conn(&s.conn);
                    if templates_only {
                        cfg = old;
                    } else {
                        if templates.is_none() {
                            cfg.prompt_templates = old.prompt_templates;
                        }
                        if !has_compact {
                            cfg.compact_prompts = old.compact_prompts;
                        }
                        if !has_default_model {
                            cfg.default_model = old.default_model;
                        }
                        if !has_default_lead_agent {
                            cfg.default_lead_agent_id = old.default_lead_agent_id;
                        }
                    }
                    if let Some(templates) = templates {
                        cfg.prompt_templates = templates;
                    }
                    save_config_conn(&s.conn, &cfg)?;
                    Ok(load_config_conn(&s.conn))
                })
            })
            .await
            .map_err(|e| e.to_string())??;
            Ok(json!({"success": true, "config": saved}))
        }

        "teams:save_preset" => {
            let preset: RoleBindingPreset =
                serde_json::from_value(payload).map_err(|e| format!("预设格式错误: {e}"))?;
            let presets = tokio::task::spawn_blocking(move || {
                with_team_store(|s| {
                    upsert_role_preset_conn(&s.conn, &preset)?;
                    load_role_presets_conn(&s.conn)
                })
            })
            .await
            .map_err(|e| e.to_string())??;
            Ok(json!({ "success": true, "presets": presets }))
        }

        "teams:delete_preset" | "teams:delete_role_preset" => {
            let domain = payload
                .get("domain")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if domain.is_empty() {
                return Err("缺少预设角色 domain".to_string());
            }
            let presets = tokio::task::spawn_blocking(move || {
                with_team_store(|s| {
                    delete_role_preset_conn(&s.conn, &domain)?;
                    load_role_presets_conn(&s.conn)
                })
            })
            .await
            .map_err(|e| e.to_string())??;
            Ok(json!({ "success": true, "presets": presets }))
        }

        "teams:back_to_binding" => {
            let run_id = payload
                .get("runId")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if run_id.is_empty() {
                return Err("缺少 runId".to_string());
            }
            if is_run_executing(&run_id) {
                return Err("任务正在执行中，请先暂停后再退回调整".to_string());
            }
            let detail = tokio::task::spawn_blocking(move || {
                with_team_store(|s| {
                    reset_run_to_team_binding_conn(&s.conn, &run_id)?;
                    load_run_detail_conn(&s.conn, &run_id, 0)
                })
            })
            .await
            .map_err(|e| e.to_string())??;
            Ok(json!({
                "success": true,
                "detail": detail,
                "isExecuting": false,
            }))
        }

        "teams:save_project" => {
            let proj: TeamProjectPreset =
                serde_json::from_value(payload).map_err(|e| format!("项目参数错误: {e}"))?;
            let (saved, custom_projects) = tokio::task::spawn_blocking(move || {
                with_team_store(|s| {
                    let saved = upsert_custom_project_conn(&s.conn, &proj)?;
                    let all = load_custom_projects_conn(&s.conn)?;
                    Ok::<_, String>((saved, all))
                })
            })
            .await
            .map_err(|e| e.to_string())??;
            Ok(json!({ "success": true, "project": saved, "customProjects": custom_projects }))
        }

        "teams:delete_project" => {
            let id = payload
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if id.is_empty() {
                return Err("缺少项目 ID".to_string());
            }
            let custom_projects = tokio::task::spawn_blocking(move || {
                with_team_store(|s| {
                    delete_custom_project_conn(&s.conn, &id)?;
                    load_custom_projects_conn(&s.conn)
                })
            })
            .await
            .map_err(|e| e.to_string())??;
            Ok(json!({ "success": true, "customProjects": custom_projects }))
        }

        "teams:send_member_note" => {
            let run_id = payload
                .get("runId")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let task_id = payload
                .get("taskId")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let note = payload
                .get("note")
                .or_else(|| payload.get("message"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let images: Vec<TeamImage> = payload
                .get("images")
                .cloned()
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default();
            let (mode, live) = send_member_note(host, &run_id, &task_id, &note, &images).await?;
            let detail = tokio::task::spawn_blocking(move || {
                with_team_store(|s| load_run_detail_conn(&s.conn, &run_id, 0))
            })
            .await
            .map_err(|e| e.to_string())??;
            Ok(json!({
                "success": true,
                "mode": mode,
                "detail": detail,
                "isExecuting": live,
            }))
        }

        "teams:append_tasks" => {
            let run_id = payload
                .get("runId")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let tasks: Vec<TeamTask> = payload
                .get("tasks")
                .cloned()
                .map(serde_json::from_value)
                .transpose()
                .map_err(|e| format!("新增成员格式无效: {e}"))?
                .unwrap_or_default();
            let spec_add = optional_string(&payload, "interfaceSpecAddition")?;
            let spec_rep = optional_string(&payload, "replaceInterfaceSpec")?;
            let auto_start = payload
                .get("autoStart")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let (detail, live) =
                append_tasks_and_dispatch(host, &run_id, tasks, spec_add, spec_rep, auto_start)
                    .await?;
            Ok(json!({
                "success": true,
                "detail": detail,
                "isExecuting": live,
            }))
        }

        "teams:plan_incremental" => {
            let run_id = payload
                .get("runId")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if run_id.is_empty() {
                return Err("缺少 runId".to_string());
            }
            let candidates: Vec<IncrementalCandidate> = payload
                .get("candidates")
                .cloned()
                .map(serde_json::from_value)
                .transpose()
                .map_err(|e| format!("项目候选参数无效: {e}"))?
                .unwrap_or_default();
            let user_note = optional_string(&payload, "userNote")?.unwrap_or_default();

            let rid_q = run_id.clone();
            let (run, existing_tasks, contracts) = tokio::task::spawn_blocking(move || {
                with_team_store(|s| {
                    let run = load_run_conn(&s.conn, &rid_q)?
                        .ok_or_else(|| format!("未找到任务: {rid_q}"))?;
                    let tasks = load_tasks_for_run_conn(&s.conn, &rid_q)?;
                    let contracts = load_contracts_for_run_conn(&s.conn, &rid_q)?;
                    Ok::<_, String>((run, tasks, contracts))
                })
            })
            .await
            .map_err(|e| e.to_string())??;

            let plan = plan_incremental_tasks(
                &host,
                &run,
                &existing_tasks,
                &contracts,
                &candidates,
                &user_note,
                &current_wd,
            )
            .await;
            Ok(json!({
                "success": true,
                "plan": plan,
            }))
        }

        "teams:plan_revision" => {
            let run_id = payload
                .get("runId")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if run_id.is_empty() {
                return Err("缺少 runId".to_string());
            }
            let rev_req = parse_revision_plan_request(&payload)?;

            let rid_q = run_id.clone();
            let (run, existing_tasks, contracts, current_round) =
                tokio::task::spawn_blocking(move || {
                    with_team_store(|s| {
                        let run = load_run_conn(&s.conn, &rid_q)?
                            .ok_or_else(|| format!("未找到任务: {rid_q}"))?;
                        let tasks = load_tasks_for_run_conn(&s.conn, &rid_q)?;
                        let contracts = load_contracts_for_run_conn(&s.conn, &rid_q)?;
                        let cur_round =
                            load_round_conn(&s.conn, &rid_q, run.current_round_no.max(1))?;
                        Ok::<_, String>((run, tasks, contracts, cur_round))
                    })
                })
                .await
                .map_err(|e| e.to_string())??;

            let plan = plan_revision_impact(
                &host,
                &run,
                &existing_tasks,
                &contracts,
                current_round.as_ref(),
                &rev_req,
                &current_wd,
            )
            .await?;
            Ok(json!({
                "success": true,
                "plan": plan,
            }))
        }

        "teams:revise_members" => {
            let run_id = payload
                .get("runId")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if run_id.is_empty() {
                return Err("缺少 runId".to_string());
            }
            let raw_targets: Vec<ReviseMemberTargetPayload> = payload
                .get("targets")
                .cloned()
                .map(serde_json::from_value)
                .transpose()
                .map_err(|e| format!("改造目标格式无效: {e}"))?
                .unwrap_or_default();
            let agent_updates: Vec<(String, String)> = raw_targets
                .iter()
                .filter_map(|t| {
                    let aid = t
                        .agent_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())?;
                    Some((t.task_id.trim().to_string(), aid.to_string()))
                })
                .collect();
            if !agent_updates.is_empty() {
                let rid_upd = run_id.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let agents = zap_neural_memory::list_neural_agents().unwrap_or_default();
                    with_team_store(|s| {
                        for (tid, aid) in agent_updates {
                            let label = if aid == "none" {
                                String::new()
                            } else {
                                agents
                                    .iter()
                                    .find(|a| a.id == aid)
                                    .map(|a| a.label.clone())
                                    .unwrap_or_default()
                            };
                            let _ = s.conn.execute(
                                "UPDATE team_tasks SET agent_id = ?1, agent_label = ?2 WHERE id = ?3 AND run_id = ?4",
                                rusqlite::params![aid, label, tid, rid_upd],
                            );
                        }
                        Ok(())
                    })
                })
                .await;
            }
            let targets: Vec<RevisionTaskTarget> = raw_targets
                .into_iter()
                .map(|t| RevisionTaskTarget {
                    task_id: t.task_id,
                    note: t.note,
                    images: t.images,
                    replace_images: t.replace_images,
                    extra_depends_on: t.extra_depends_on,
                })
                .collect();
            let spec_add = optional_string(&payload, "interfaceSpecAddition")?;
            let spec_rep = optional_string(&payload, "replaceInterfaceSpec")?;
            let auto_start = payload
                .get("autoStart")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let new_tasks: Vec<TeamTask> = payload
                .get("newTasks")
                .cloned()
                .map(serde_json::from_value)
                .transpose()
                .map_err(|e| format!("本轮新增成员格式无效: {e}"))?
                .unwrap_or_default();
            let round_opts = RevisionRoundOptions {
                round_requirement: optional_string(&payload, "roundRequirement")?,
                round_title: optional_string(&payload, "roundTitle")?,
                requires_sql: payload.get("requiresSql").and_then(|v| v.as_bool()),
                sql_note: optional_string(&payload, "sqlNote")?,
                in_place_rework: payload
                    .get("inPlaceRework")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                fresh_sessions: payload
                    .get("freshSessions")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                new_tasks,
            };
            let (detail, live, retired_sessions, created_task_ids) = dispatch_member_revision(
                host, &run_id, targets, spec_add, spec_rep, auto_start, round_opts,
            )
            .await?;
            Ok(json!({
                "success": true,
                "detail": detail,
                "isExecuting": live,
                "retiredSessions": retired_sessions,
                "createdTaskIds": created_task_ids,
            }))
        }

        "teams:start_lead_analysis" => {
            let kind = payload
                .get("kind")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            match kind.as_str() {
                "new_run" => {
                    let req = parse_analyze_new_run_request(&payload);
                    if req.goal.trim().is_empty() && req.images.is_empty() {
                        return Err("请先输入需求目标或上传参考截图，再让主控分析".to_string());
                    }
                    let req_run_id = req.run_id.clone().unwrap_or_default();
                    let scope_key = optional_string(&payload, "scopeKey")?
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| "new_run".to_string());
                    let title = optional_string(&payload, "title")?
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| {
                            if req.mode.trim().eq_ignore_ascii_case("triage") {
                                "跨库联合会诊 · 主控需求分析".to_string()
                            } else {
                                "新建任务单 · 主控代码分析".to_string()
                            }
                        });
                    let model_hint = req.lead_model.clone().unwrap_or_default();
                    let (snap, reporter, cancel) = create_lead_analysis_job(
                        Arc::clone(&host),
                        "new_run",
                        &scope_key,
                        &req_run_id,
                        &title,
                        &model_hint,
                    );
                    let host_bg = Arc::clone(&host);
                    let wd_bg = current_wd.clone();
                    tokio::spawn(async move {
                        match analyze_new_run_with_lead_observed(
                            &host_bg,
                            &req,
                            &wd_bg,
                            Some(&cancel),
                            Some(&reporter),
                        )
                        .await
                        {
                            Ok(analysis) => {
                                if cancel.is_cancelled() {
                                    reporter.finish_cancelled();
                                } else {
                                    reporter.finish_ok(json!({ "analysis": analysis }));
                                }
                            }
                            Err(err) => {
                                if cancel.is_cancelled() {
                                    reporter.finish_cancelled();
                                } else {
                                    reporter.finish_err(err);
                                }
                            }
                        }
                    });
                    Ok(json!({ "success": true, "job": snap }))
                }
                "revision" => {
                    let run_id = payload
                        .get("runId")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    if run_id.is_empty() {
                        return Err("缺少 runId".to_string());
                    }
                    let rev_req = parse_revision_plan_request(&payload)?;
                    if rev_req.instruction.trim().is_empty()
                        && rev_req.sql_note.trim().is_empty()
                        && rev_req.images.is_empty()
                    {
                        return Err("请先输入本轮需求或上传参考图，再发起主控智能评估".to_string());
                    }
                    let rid_q = run_id.clone();
                    let (run, existing_tasks, contracts, current_round) =
                        tokio::task::spawn_blocking(move || {
                            with_team_store(|s| {
                                let run = load_run_conn(&s.conn, &rid_q)?
                                    .ok_or_else(|| format!("未找到任务: {rid_q}"))?;
                                let tasks = load_tasks_for_run_conn(&s.conn, &rid_q)?;
                                let contracts = load_contracts_for_run_conn(&s.conn, &rid_q)?;
                                let cur_round =
                                    load_round_conn(&s.conn, &rid_q, run.current_round_no.max(1))?;
                                Ok::<_, String>((run, tasks, contracts, cur_round))
                            })
                        })
                        .await
                        .map_err(|e| e.to_string())??;
                    if existing_tasks.is_empty() {
                        return Err("当前任务单尚无成员，无法由主控进行评估分配".to_string());
                    }
                    let scope_key = optional_string(&payload, "scopeKey")?
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| format!("revision:{run_id}"));
                    let default_title = if rev_req.round_scope == "rework_current" {
                        format!("返工第 {} 期 · {}", run.current_round_no.max(1), run.title)
                    } else if rev_req.round_scope == "new_round" {
                        format!(
                            "第 {} 期评估 · {}",
                            run.current_round_no.max(1) + 1,
                            run.title
                        )
                    } else {
                        format!("主控变更评估 · {}", run.title)
                    };
                    let title = optional_string(&payload, "title")?
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or(default_title);
                    let (snap, reporter, cancel) = create_lead_analysis_job(
                        Arc::clone(&host),
                        "revision",
                        &scope_key,
                        &run_id,
                        &title,
                        &run.lead_model,
                    );
                    let host_bg = Arc::clone(&host);
                    let wd_bg = current_wd.clone();
                    tokio::spawn(async move {
                        match plan_revision_impact_observed(
                            &host_bg,
                            &run,
                            &existing_tasks,
                            &contracts,
                            current_round.as_ref(),
                            &rev_req,
                            &wd_bg,
                            Some(&cancel),
                            Some(&reporter),
                        )
                        .await
                        {
                            Ok(plan) => {
                                if cancel.is_cancelled() {
                                    reporter.finish_cancelled();
                                } else {
                                    reporter.finish_ok(json!({ "plan": plan }));
                                }
                            }
                            Err(err) => {
                                if cancel.is_cancelled() {
                                    reporter.finish_cancelled();
                                } else {
                                    reporter.finish_err(err);
                                }
                            }
                        }
                    });
                    Ok(json!({ "success": true, "job": snap }))
                }
                "incremental" => {
                    let run_id = payload
                        .get("runId")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    if run_id.is_empty() {
                        return Err("缺少 runId".to_string());
                    }
                    let candidates: Vec<IncrementalCandidate> = payload
                        .get("candidates")
                        .cloned()
                        .map(serde_json::from_value)
                        .transpose()
                        .map_err(|e| format!("项目候选参数无效: {e}"))?
                        .unwrap_or_default();
                    let user_note = optional_string(&payload, "userNote")?.unwrap_or_default();
                    let rid_q = run_id.clone();
                    let (run, existing_tasks, contracts) = tokio::task::spawn_blocking(move || {
                        with_team_store(|s| {
                            let run = load_run_conn(&s.conn, &rid_q)?
                                .ok_or_else(|| format!("未找到任务: {rid_q}"))?;
                            let tasks = load_tasks_for_run_conn(&s.conn, &rid_q)?;
                            let contracts = load_contracts_for_run_conn(&s.conn, &rid_q)?;
                            Ok::<_, String>((run, tasks, contracts))
                        })
                    })
                    .await
                    .map_err(|e| e.to_string())??;
                    let scope_key = optional_string(&payload, "scopeKey")?
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| format!("incremental:{run_id}"));
                    let title = optional_string(&payload, "title")?
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| format!("新增协同成员评估 · {}", run.title));
                    let (snap, reporter, cancel) = create_lead_analysis_job(
                        Arc::clone(&host),
                        "incremental",
                        &scope_key,
                        &run_id,
                        &title,
                        &run.lead_model,
                    );
                    let host_bg = Arc::clone(&host);
                    let wd_bg = current_wd.clone();
                    tokio::spawn(async move {
                        let plan = plan_incremental_tasks_observed(
                            &host_bg,
                            &run,
                            &existing_tasks,
                            &contracts,
                            &candidates,
                            &user_note,
                            &wd_bg,
                            Some(&cancel),
                            Some(&reporter),
                        )
                        .await;
                        if cancel.is_cancelled() {
                            reporter.finish_cancelled();
                        } else {
                            reporter.finish_ok(json!({ "plan": plan }));
                        }
                    });
                    Ok(json!({ "success": true, "job": snap }))
                }
                other => Err(format!("未知的主控分析作业类型: {other}")),
            }
        }

        "teams:get_lead_analysis" => {
            let job_id = optional_string(&payload, "jobId")?.unwrap_or_default();
            let scope_key = optional_string(&payload, "scopeKey")?.unwrap_or_default();
            let job = if !job_id.trim().is_empty() {
                get_lead_analysis_job(&job_id)
            } else if !scope_key.trim().is_empty() {
                get_latest_lead_analysis_by_scope(&scope_key)
            } else {
                return Err("缺少 jobId 或 scopeKey".to_string());
            };
            Ok(json!({
                "success": true,
                "job": job,
            }))
        }

        "teams:list_lead_analyses" => {
            let jobs = list_lead_analysis_jobs();
            Ok(json!({
                "success": true,
                "jobs": jobs,
            }))
        }

        "teams:cancel_lead_analysis" => {
            let job_id = optional_string(&payload, "jobId")?.unwrap_or_default();
            if job_id.trim().is_empty() {
                return Err("缺少 jobId".to_string());
            }
            let job = cancel_lead_analysis_job(&job_id);
            Ok(json!({
                "success": true,
                "job": job,
            }))
        }

        other => Err(format!("未知的 zap-agent-teams RPC 动作: {other}")),
    }
}

fn parse_analyze_new_run_request(payload: &Value) -> AnalyzeNewRunRequest {
    let run_id = payload
        .get("runId")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let goal = payload
        .get("goal")
        .or_else(|| payload.get("userGoal"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let mode = payload
        .get("mode")
        .and_then(|v| v.as_str())
        .unwrap_or("pipeline")
        .to_string();
    let lead_model = payload
        .get("leadModel")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let lead_agent_id = payload
        .get("leadAgentId")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let sql_agent_id = payload
        .get("sqlAgentId")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let selected_projects = parse_selected_projects_from_payload(payload);
    let images: Vec<TeamImage> = payload
        .get("images")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    AnalyzeNewRunRequest {
        run_id,
        goal,
        mode,
        lead_model,
        lead_agent_id,
        sql_agent_id,
        selected_projects,
        images,
    }
}

fn parse_revision_plan_request(payload: &Value) -> Result<RevisionPlanRequest, String> {
    let primary_task_id = optional_string(payload, "primaryTaskId")?
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let instruction = payload
        .get("instruction")
        .or_else(|| payload.get("note"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let images: Vec<TeamImage> = payload
        .get("images")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    let round_scope = optional_string(payload, "roundScope")?
        .unwrap_or_default()
        .trim()
        .to_string();
    let requires_sql = payload
        .get("requiresSql")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let sql_note = optional_string(payload, "sqlNote")?
        .unwrap_or_default()
        .trim()
        .to_string();
    let sql_agent_id = optional_string(payload, "sqlAgentId")?
        .unwrap_or_default()
        .trim()
        .to_string();
    let separate_sql_member = payload
        .get("separateSqlMember")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let allow_new_members = payload
        .get("allowNewMembers")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let available_projects: Vec<RevisionPlanProjectHint> = payload
        .get("availableProjects")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    let member_image_hints: Vec<String> = payload
        .get("memberImageHints")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    let draft_new_members: Vec<RevisionPlanDraftNewMember> = payload
        .get("draftNewMembers")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    Ok(RevisionPlanRequest {
        primary_task_id,
        instruction,
        images,
        round_scope,
        requires_sql,
        sql_note,
        sql_agent_id,
        separate_sql_member,
        allow_new_members,
        available_projects,
        member_image_hints,
        draft_new_members,
    })
}

fn enrich_runs_json(
    runs: Vec<super::types::TeamRun>,
    status_map: &std::collections::HashMap<String, Vec<String>>,
) -> (Vec<Value>, usize) {
    let mut active_count = 0usize;
    let list = runs
        .into_iter()
        .map(|r| {
            let live = is_run_executing(&r.id);
            if live || r.status == "running" {
                active_count += 1;
            }
            let statuses = status_map.get(&r.id).cloned().unwrap_or_default();
            let total = statuses.len();
            let done = statuses
                .iter()
                .filter(|s| s.as_str() == "completed")
                .count();
            let mut v = serde_json::to_value(&r).unwrap_or_else(|_| json!({}));
            if let Some(obj) = v.as_object_mut() {
                obj.insert("isExecuting".to_string(), json!(live));
                obj.insert("taskStatuses".to_string(), json!(statuses));
                obj.insert("taskCount".to_string(), json!(total));
                obj.insert("completedTaskCount".to_string(), json!(done));
            }
            v
        })
        .collect();
    (list, active_count)
}

async fn save_draft_internal(
    host: &dyn TeamHost,
    mut parsed: SaveDraftPayload,
) -> Result<super::types::TeamRunDetail, String> {
    if let Some(ref overrides) = parsed.prompt_overrides {
        validate_prompt_map(overrides)?;
    }
    let agents =
        tokio::task::spawn_blocking(|| zap_neural_memory::list_neural_agents().unwrap_or_default())
            .await
            .unwrap_or_default();

    let now = now_ts();
    for (idx, t) in parsed.tasks.iter_mut().enumerate() {
        if t.id.trim().is_empty() {
            t.id = new_team_id("tsk");
        }
        t.run_id = parsed.run_id.clone();
        t.domain = normalize_domain(&t.domain);
        t.sort_order = idx;
        t.working_dir = clean_path_str(&t.working_dir);
        t.project_hash = if t.working_dir.is_empty() {
            String::new()
        } else {
            host.hash_path(Path::new(&t.working_dir))
        };
        t.agent_label = agents
            .iter()
            .find(|a| a.id == t.agent_id)
            .map(|a| a.label.clone())
            .unwrap_or_default();
        if t.updated_at.is_empty() {
            t.updated_at = now.clone();
        }
    }

    let _ = compute_and_assign_waves(&mut parsed.tasks)?;

    tokio::task::spawn_blocking(move || {
        with_team_store(|s| {
            let _ = update_run_draft_cas_conn(
                &mut s.conn,
                &parsed.run_id,
                parsed.expected_revision,
                &parsed.title,
                parsed.auto_verify,
                parsed.max_repairs,
                &parsed.lead_model,
                parsed.requires_db,
                &parsed.tasks,
                &RunDraftExtras {
                    sql_working_dir: parsed.sql_working_dir.as_deref(),
                    sql_agent_id: parsed.sql_agent_id.as_deref(),
                    sql_model: parsed.sql_model.as_deref(),
                    interface_spec: parsed.interface_spec.as_deref(),
                    prompt_overrides: parsed.prompt_overrides.as_ref(),
                    lead_agent_id: parsed.lead_agent_id.as_deref(),
                    clarifications: parsed.clarifications.as_deref(),
                },
            )?;
            if parsed.execution_plan.is_some() || parsed.sql_schema_draft.is_some() {
                let _ = update_run_design_texts_conn(
                    &s.conn,
                    &parsed.run_id,
                    parsed.execution_plan.as_deref(),
                    parsed.sql_schema_draft.as_deref(),
                )?;
            }
            for t in &parsed.tasks {
                if !t.working_dir.is_empty() && Path::new(&t.working_dir).is_dir() {
                    let _ = upsert_role_preset_conn(
                        &s.conn,
                        &RoleBindingPreset {
                            domain: t.domain.clone(),
                            working_dir: t.working_dir.clone(),
                            agent_id: t.agent_id.clone(),
                            model: t.model.clone(),
                            updated_at: String::new(),
                        },
                    );
                }
            }
            let detail = load_run_detail_conn(&s.conn, &parsed.run_id, 0)?
                .ok_or_else(|| "更新后读取任务失败".to_string())?;
            if !detail.run.sql_session_id.trim().is_empty() {
                let _ = zap_neural_memory::bind_session_neural_agent(
                    &detail.run.sql_session_id,
                    &detail.run.sql_agent_id,
                );
            }
            if !detail.run.lead_session_id.trim().is_empty() {
                let _ = zap_neural_memory::bind_session_neural_agent(
                    &detail.run.lead_session_id,
                    &detail.run.lead_agent_id,
                );
            }
            for t in &detail.tasks {
                if !t.session_id.trim().is_empty() {
                    let _ =
                        zap_neural_memory::bind_session_neural_agent(&t.session_id, &t.agent_id);
                }
            }
            Ok(detail)
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

fn list_subdirectories(target: &Path) -> Result<Value, String> {
    let resolved = if target.exists() && target.is_dir() {
        target.to_path_buf()
    } else if let Some(parent) = target.parent().filter(|p| p.exists() && p.is_dir()) {
        parent.to_path_buf()
    } else {
        std::env::current_dir().map_err(|e| e.to_string())?
    };

    let mut dirs = Vec::new();
    let entries = std::fs::read_dir(&resolved)
        .map_err(|e| format!("无法读取目录 {}: {e}", resolved.display()))?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.starts_with('.') {
                dirs.push(json!({
                    "name": name,
                    "path": path_to_clean_str(&p),
                }));
            }
        }
    }
    dirs.sort_by(|a, b| {
        let an = a.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let bn = b.get("name").and_then(|v| v.as_str()).unwrap_or("");
        an.to_ascii_lowercase().cmp(&bn.to_ascii_lowercase())
    });

    // Windows 盘符快捷切换列表
    let mut drives: Vec<String> = Vec::new();
    #[cfg(windows)]
    {
        for letter in b'C'..=b'Z' {
            let d = format!("{}:/", letter as char);
            if Path::new(&d).is_dir() {
                drives.push(d);
            }
        }
    }

    let parent = resolved.parent().map(path_to_clean_str).unwrap_or_default();

    Ok(json!({
        "success": true,
        "current": path_to_clean_str(&resolved),
        "parent": parent,
        "drives": drives,
        "dirs": dirs,
    }))
}

fn optional_string(payload: &Value, key: &str) -> Result<Option<String>, String> {
    payload
        .get(key)
        .map(|v| {
            v.as_str()
                .map(str::to_string)
                .ok_or_else(|| format!("参数 {key} 必须为字符串"))
        })
        .transpose()
}

fn validate_template_id(id: &str) -> Result<(), String> {
    let (base, domain) = id
        .split_once(':')
        .map(|(a, b)| (a, Some(b)))
        .unwrap_or((id, None));
    if let (Some(meta), Some(domain)) = (get_prompt_meta(base), domain) {
        match meta.domain_scope {
            super::prompts::PromptDomainScope::None => {
                return Err(format!("该提示词不支持 domain 后缀: {id}"));
            }
            super::prompts::PromptDomainScope::Sql if domain != "sql" => {
                return Err(format!("SQL 阶段提示词仅支持 sql 领域: {id}"));
            }
            _ => {}
        }
    }
    if get_prompt_meta(base).is_none()
        || domain
            .map(|d| {
                d.is_empty()
                    || !d
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            })
            .unwrap_or(false)
    {
        return Err(format!("未知或无效的提示词模板 ID: {id}"));
    }
    Ok(())
}

fn validate_prompt_map(map: &BTreeMap<String, String>) -> Result<(), String> {
    for id in map.keys() {
        validate_template_id(id)?;
    }
    Ok(())
}

fn parse_prompt_map(
    payload: &Value,
    key: &str,
) -> Result<Option<BTreeMap<String, String>>, String> {
    let map: Option<BTreeMap<String, String>> = payload
        .get(key)
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| format!("参数 {key} 格式无效: {e}"))?;
    if let Some(ref map) = map {
        validate_prompt_map(map)?;
    }
    Ok(map)
}

#[cfg(test)]
mod prompt_validation_tests {
    use super::*;

    #[test]
    fn guard_suffix_is_rejected_in_ids_and_maps() {
        for id in [
            super::super::prompts::TPL_SYS_GUARD_READONLY,
            super::super::prompts::TPL_SYS_GUARD_COLLAB,
        ] {
            assert!(validate_template_id(id).is_ok());
            let suffixed = format!("{id}:backend");
            assert!(validate_template_id(&suffixed).is_err());
            assert!(
                validate_prompt_map(&BTreeMap::from([(suffixed.clone(), "draft".into())])).is_err()
            );
            let payload = json!({"promptTemplates": {(suffixed): "draft"}});
            assert!(parse_prompt_map(&payload, "promptTemplates").is_err());
        }
    }

    #[test]
    fn role_suffix_and_prompt_map_types_are_validated() {
        let id = format!("{}:frontend", super::super::prompts::TPL_WORKER_PIPELINE);
        assert!(validate_template_id(&id).is_ok());
        assert!(validate_template_id(&format!("{id}:extra")).is_err());
        assert!(parse_prompt_map(&json!({"promptTemplates": []}), "promptTemplates").is_err());
        assert!(
            parse_prompt_map(&json!({"promptTemplates": {(id): 42}}), "promptTemplates").is_err()
        );
        assert!(parse_prompt_map(&json!({}), "promptTemplates")
            .unwrap()
            .is_none());
    }
}

async fn save_design_payload(
    host: &dyn TeamHost,
    payload: &Value,
    run_id: &str,
) -> Result<(), String> {
    if payload.get("tasks").is_some() {
        let parsed =
            serde_json::from_value(payload.clone()).map_err(|e| format!("任务参数无效: {e}"))?;
        save_draft_internal(host, parsed).await?;
    } else {
        let ep = optional_string(payload, "executionPlan")?;
        let sql = optional_string(payload, "sqlSchemaDraft")?;
        if ep.is_some() || sql.is_some() {
            let id = run_id.to_string();
            tokio::task::spawn_blocking(move || {
                with_team_store(|s| {
                    load_run_conn(&s.conn, &id)?.ok_or_else(|| format!("未找到任务: {id}"))?;
                    update_run_design_texts_conn(&s.conn, &id, ep.as_deref(), sql.as_deref())
                })
            })
            .await
            .map_err(|e| e.to_string())??;
        }
    }
    Ok(())
}
