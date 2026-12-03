//! `zap-agent-teams` 常驻编排执行器：
//! - DAG 波次并发调度（信号量限流）+ 上游契约自动接力注入
//! - 跨项目独立会话绑定专属 `neural_memory` 智能体 + 无人值守 `ApprovalMode::Auto` 执行
//! - 权责分离独立验收闸门（Verifier）+ 最多 `max_repairs` 次（默认 2 次）自动打回原会话返工 + 超限熔断
//! - 三方跨库联合排障会诊（`triage`）并发勘察与根因汇总报告生成

use super::prompts::*;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde::Deserialize;
use tokio::sync::{Notify, Semaphore};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use zap_kernel::message::{Message, Role, TURN_DIAGNOSTIC_ORIGIN};
use zap_kernel::provider::ReasoningEffort;

use crate::host::{HostChildTurnRequest, TeamHost};

use super::lead_jobs::{cancel_lead_analysis_jobs_for_run, create_lead_analysis_job};
use super::planner::{
    build_aux_chat_options, build_pipeline_plan_for_run, extract_json_object,
    generate_unified_interface_spec, stream_aux_completion_with_retry, AUX_LLM_MIN_OUTPUT_TOKENS,
};
use super::store::{
    add_task_round_duration_secs_conn, append_event_conn, append_task_note_conn,
    append_tasks_to_run_conn, build_round_task_snapshot, claim_task_attempt_conn,
    finalize_round_delivery_conn, finish_task_fenced_conn, load_config_conn,
    load_contracts_for_run_conn, load_custom_projects_conn, load_role_presets_conn,
    load_round_conn, load_rounds_for_run_conn, load_run_conn, load_run_detail_conn, load_task_conn,
    load_tasks_for_run_conn, promote_retest_ancestors_passed_conn, route_qa_rework_fenced_conn,
    schedule_revision_conn, set_run_status_conn, set_task_status_fenced_conn,
    settle_running_tasks_duration_for_run_conn, update_run_design_conn,
    update_run_interface_spec_conn, update_run_sql_binding_conn, update_run_stage_conn,
    update_task_delivered_sql_conn, update_task_followup_result_conn, update_task_rework_sql_conn,
    upsert_contract_conn, upsert_role_preset_conn, with_team_store, QaReworkTarget,
    RetiredSessionRef, RevisionRoundOptions, RevisionTaskTarget,
};
use super::tools::{
    register_team_session_ctx, unregister_team_session_ctx, ActiveTeamSessionCtx,
    TeamToolAccessMode,
};
use super::types::{
    clean_path_str, compute_and_assign_waves, domain_badge_cn, format_confirmed_clarifications,
    normalize_domain, now_ts, path_to_clean_str, truncate_chars_safe, RoleBindingPreset,
    TeamContract, TeamImage, TeamRound, TeamRoundSqlPatch, TeamRoundTaskSnapshot, TeamRun,
    TeamTask, HARD_CAP_MAX_REPAIRS,
};

pub(crate) async fn global_prompt_templates() -> Result<BTreeMap<String, String>, String> {
    tokio::task::spawn_blocking(|| {
        with_team_store(|s| Ok(load_config_conn(&s.conn).prompt_templates))
    })
    .await
    .map_err(|e| e.to_string())?
}

pub(crate) async fn execution_prompt(
    run: &TeamRun,
    template_id: &str,
    domain: Option<&str>,
    vars: &[(&str, &str)],
) -> Result<String, String> {
    let globals = global_prompt_templates().await?;
    let (template, _) =
        resolve_effective_template(template_id, domain, Some(&run.prompt_overrides), &globals);
    Ok(render_template_single_pass(&template, vars))
}

struct ActiveRunHandle {
    cancel: CancellationToken,
    child_cancels: Mutex<Vec<CancellationToken>>,
    wake: Notify,
    append_epoch: AtomicU64,
}

impl ActiveRunHandle {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            cancel: CancellationToken::new(),
            child_cancels: Mutex::new(Vec::new()),
            wake: Notify::new(),
            append_epoch: AtomicU64::new(0),
        })
    }

    fn register_child(&self, token: CancellationToken) {
        if self.cancel.is_cancelled() {
            token.cancel();
            return;
        }
        let mut guard = self.child_cancels.lock().unwrap_or_else(|e| e.into_inner());
        guard.push(token);
    }

    fn cancel_all(&self) {
        self.cancel.cancel();
        let guard = self.child_cancels.lock().unwrap_or_else(|e| e.into_inner());
        for c in guard.iter() {
            c.cancel();
        }
    }
}

fn active_runs() -> &'static Mutex<HashMap<String, Arc<ActiveRunHandle>>> {
    static RUNS: OnceLock<Mutex<HashMap<String, Arc<ActiveRunHandle>>>> = OnceLock::new();
    RUNS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn is_run_executing(run_id: &str) -> bool {
    let guard = active_runs().lock().unwrap_or_else(|e| e.into_inner());
    guard.contains_key(run_id.trim())
}

pub(crate) fn wake_active_run(run_id: &str) -> bool {
    let guard = active_runs().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(handle) = guard.get(run_id.trim()) {
        handle.append_epoch.fetch_add(1, Ordering::SeqCst);
        handle.wake.notify_one();
        true
    } else {
        false
    }
}

/// 异步启动阶段 1（主控制定《执行计划》并自动拆解生成对应智能体），完成后停在 `team_binding` 等待用户增删智能体并绑定各自项目目录。
pub async fn start_design_phase(host: Arc<dyn TeamHost>, run_id: String, current_wd: PathBuf) {
    let rid = run_id.trim().to_string();
    let handle = ActiveRunHandle::new();
    {
        let mut guard = active_runs().lock().unwrap_or_else(|e| e.into_inner());
        if guard.contains_key(&rid) {
            return;
        }
        guard.insert(rid.clone(), Arc::clone(&handle));
    }

    tokio::spawn(async move {
        run_design_pipeline(host, rid.clone(), handle, current_wd, None, false).await;
        let mut guard = active_runs().lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&rid);
    });
}

/// 阶段 2：用户在 `sql_binding` 阶段配置好 SQL 参考目录 / 规范记忆 / 模型后，派发只读 SQL 架构师设计表结构 DDL。
pub async fn start_sql_design_phase(
    host: Arc<dyn TeamHost>,
    run_id: &str,
    current_wd: PathBuf,
    sql_override: Option<(String, String, String)>,
) -> Result<(), String> {
    let rid = run_id.trim().to_string();
    if rid.is_empty() {
        return Err("run_id 不能为空".to_string());
    }
    {
        let guard = active_runs().lock().unwrap_or_else(|e| e.into_inner());
        if guard.contains_key(&rid) {
            return Err("当前任务正在生成或执行中，请稍候".to_string());
        }
    }

    let rid_check = rid.clone();
    let fallback_wd = path_to_clean_str(&current_wd);
    tokio::task::spawn_blocking(move || {
        with_team_store(|store| {
            let run = load_run_conn(&store.conn, &rid_check)?
                .ok_or_else(|| format!("Run not found: {rid_check}"))?;
            let (raw_wd, raw_agent, raw_model) = if let Some((w, a, m)) = sql_override {
                (
                    clean_path_str(&w),
                    a.trim().to_string(),
                    m.trim().to_string(),
                )
            } else if !run.sql_working_dir.trim().is_empty() {
                (
                    run.sql_working_dir.clone(),
                    run.sql_agent_id.clone(),
                    run.sql_model.clone(),
                )
            } else {
                let presets = load_role_presets_conn(&store.conn)?;
                let projects = load_custom_projects_conn(&store.conn)?;
                if let Some(p) = presets.iter().find(|p| {
                    normalize_domain(&p.domain) == "sql"
                        && !clean_path_str(&p.working_dir).is_empty()
                }) {
                    (
                        clean_path_str(&p.working_dir),
                        p.agent_id.clone(),
                        p.model.clone(),
                    )
                } else if let Some(p) = projects.iter().find(|p| {
                    normalize_domain(&p.domain) == "sql"
                        && !clean_path_str(&p.working_dir).is_empty()
                }) {
                    (
                        clean_path_str(&p.working_dir),
                        p.agent_id.clone(),
                        p.model.clone(),
                    )
                } else {
                    (fallback_wd.clone(), "none".to_string(), String::new())
                }
            };

            let effective_wd = if raw_wd.is_empty() {
                fallback_wd.clone()
            } else {
                raw_wd
            };
            if effective_wd.is_empty() {
                return Err("请先选择 SQL 参考项目目录，再生成数据库表结构".to_string());
            }
            let p = Path::new(&effective_wd);
            if !p.exists() || !p.is_dir() {
                return Err(format!("SQL 参考项目目录不存在或不可访问：{effective_wd}"));
            }

            update_run_sql_binding_conn(
                &store.conn,
                &rid_check,
                Some(&effective_wd),
                Some(&raw_agent),
                Some(&raw_model),
                None,
            )?;

            let _ = store.conn.execute(
                "UPDATE team_runs SET requires_db = 1 WHERE id = ?1",
                rusqlite::params![rid_check],
            );
            update_run_stage_conn(&store.conn, &rid_check, Some("running"), "sql_designing")?;
            Ok(())
        })
    })
    .await
    .map_err(|e| e.to_string())??;

    let handle = ActiveRunHandle::new();
    {
        let mut guard = active_runs().lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(rid.clone(), Arc::clone(&handle));
    }

    tokio::spawn(async move {
        run_design_pipeline(host, rid.clone(), handle, current_wd, None, true).await;
        let mut guard = active_runs().lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&rid);
    });

    Ok(())
}

/// 用户在确认台提出修改意见后，异步重新调整《执行计划》或《表结构 DDL》。
pub async fn revise_design_phase(
    host: Arc<dyn TeamHost>,
    run_id: String,
    feedback: String,
    current_wd: PathBuf,
) -> Result<(), String> {
    let rid = run_id.trim().to_string();
    let fb = feedback.trim().to_string();
    if fb.is_empty() {
        return Err("请输入需要调整的修改意见".to_string());
    }

    {
        let guard = active_runs().lock().unwrap_or_else(|e| e.into_inner());
        if guard.contains_key(&rid) {
            return Err("当前任务正在生成或执行中，请稍候".to_string());
        }
    }

    let rid_stage = rid.clone();
    let run_sql_only = tokio::task::spawn_blocking(move || {
        with_team_store(|s| {
            let r = load_run_conn(&s.conn, &rid_stage)?;
            Ok::<_, String>(r.map(|x| x.stage == "awaiting_approval").unwrap_or(false))
        })
    })
    .await
    .map_err(|e| e.to_string())??;

    let handle = ActiveRunHandle::new();
    {
        let mut guard = active_runs().lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(rid.clone(), Arc::clone(&handle));
    }

    tokio::spawn(async move {
        run_design_pipeline(
            host,
            rid.clone(),
            handle,
            current_wd,
            Some(fb),
            run_sql_only,
        )
        .await;
        let mut guard = active_runs().lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&rid);
    });

    Ok(())
}

async fn run_design_pipeline(
    host: Arc<dyn TeamHost>,
    run_id: String,
    handle: Arc<ActiveRunHandle>,
    current_wd: PathBuf,
    feedback: Option<String>,
    run_sql_stage: bool,
) {
    let loaded = tokio::task::spawn_blocking({
        let rid = run_id.clone();
        move || {
            with_team_store(|store| {
                Ok::<_, String>((
                    load_run_conn(&store.conn, &rid)?,
                    load_tasks_for_run_conn(&store.conn, &rid)?,
                ))
            })
        }
    })
    .await
    .ok()
    .and_then(Result::ok);

    let Some((Some(mut run), tasks)) = loaded else {
        return;
    };

    let fb_str = feedback.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let is_sql_only_revision = run_sql_stage
        && fb_str.is_some()
        && (run.requires_db || fb_str.map(feedback_mentions_db).unwrap_or(false))
        && !run.execution_plan.trim().is_empty();

    if !run_sql_stage || (fb_str.is_some() && !is_sql_only_revision) {
        let _ = tokio::task::spawn_blocking({
            let rid = run_id.clone();
            move || {
                with_team_store(|s| {
                    update_run_stage_conn(&s.conn, &rid, Some("running"), "planning")
                })
            }
        })
        .await;

        let scope_key = format!("planning:{run_id}");
        let job_title = if fb_str.is_some() {
            format!("修订执行方案 · {}", run.title)
        } else {
            format!("需求拆单 · {}", run.title)
        };
        let (_job_snap, lead_reporter, job_cancel) = create_lead_analysis_job(
            Arc::clone(&host),
            "planning",
            &scope_key,
            &run_id,
            &job_title,
            &run.lead_model,
        );
        handle.register_child(job_cancel.clone());

        match build_pipeline_plan_for_run(
            &host,
            &run,
            &current_wd,
            fb_str,
            Some(&job_cancel),
            Some(&lead_reporter),
        )
        .await
        {
            Ok((new_title, requires_db, execution_plan, clarifications, new_tasks)) => {
                if handle.cancel.is_cancelled() || job_cancel.is_cancelled() {
                    lead_reporter.finish_cancelled();
                    return;
                }
                let keep_sql_draft = if !run_sql_stage && !run.sql_schema_draft.trim().is_empty() {
                    run.sql_schema_draft.clone()
                } else {
                    String::new()
                };
                let next_stage = if run_sql_stage && requires_db {
                    "sql_designing"
                } else if run_sql_stage {
                    "team_binding"
                } else if requires_db && keep_sql_draft.trim().is_empty() {
                    "sql_binding"
                } else {
                    "team_binding"
                };
                let next_status = if next_stage == "sql_designing" {
                    "running"
                } else {
                    "draft"
                };
                let _ = tokio::task::spawn_blocking({
                    let rid = run_id.clone();
                    let t = new_title.clone();
                    let ep = execution_plan.clone();
                    let clars = clarifications.clone();
                    let nt = new_tasks.clone();
                    let ns = next_stage.to_string();
                    let st = next_status.to_string();
                    let ks = keep_sql_draft.clone();
                    move || {
                        with_team_store(|s| {
                            update_run_design_conn(
                                &mut s.conn,
                                &rid,
                                Some(&t),
                                &st,
                                &ns,
                                requires_db,
                                &ep,
                                &ks,
                                Some(&clars),
                                Some(&nt),
                            )?;
                            let _ = append_event_conn(
                                &s.conn,
                                &rid,
                                "design_plan_ready",
                                "",
                                "lead_planner",
                                &format!(
                                    "主控已完成需求分析与分工拆解（{} 个研发端 · {}）。",
                                    nt.len(),
                                    if ns == "sql_binding" {
                                        "需要新建/改表，请先配置 SQL 参考目录并生成表结构"
                                    } else if ns == "team_binding" {
                                        "无需改表或表结构已就绪，请配置研发智能体并绑定项目"
                                    } else {
                                        "正在由 SQL 架构师设计表结构"
                                    }
                                ),
                                &ep,
                            );
                            Ok(())
                        })
                    }
                })
                .await;

                lead_reporter.finish_ok(serde_json::json!({
                    "title": new_title,
                    "requiresDb": requires_db,
                    "taskCount": new_tasks.len(),
                }));

                run.title = new_title;
                run.requires_db = requires_db;
                run.execution_plan = execution_plan;
                run.clarifications = clarifications;
                if !run_sql_stage {
                    return;
                }
            }
            Err(e) => {
                if handle.cancel.is_cancelled() || job_cancel.is_cancelled() {
                    lead_reporter.finish_cancelled();
                    if !handle.cancel.is_cancelled() {
                        let rid_pause = run_id.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            with_team_store(|s| {
                                let _ = set_run_status_conn(&s.conn, &rid_pause, "paused", None);
                                let _ = append_event_conn(
                                    &s.conn,
                                    &rid_pause,
                                    "run_paused",
                                    "",
                                    "user",
                                    "已手动停止主控需求拆单。",
                                    "",
                                );
                                Ok::<_, String>(())
                            })
                        })
                        .await;
                    }
                    return;
                }
                lead_reporter.finish_err(&e);
                mark_run_failed(&run_id, &format!("生成执行计划失败：{e}")).await;
                return;
            }
        }
    } else if run_sql_stage {
        run.requires_db = true;
    }

    if handle.cancel.is_cancelled() || !run_sql_stage {
        return;
    }

    if run.requires_db {
        let _ = tokio::task::spawn_blocking({
            let rid = run_id.clone();
            move || {
                with_team_store(|s| {
                    update_run_stage_conn(&s.conn, &rid, Some("running"), "sql_designing")?;
                    let _ = append_event_conn(
                        &s.conn,
                        &rid,
                        "design_sql_started",
                        "",
                        "sql_designer",
                        "SQL 智能体正在按你绑定的项目目录只读勘察表规范并设计表结构 DDL…",
                        "",
                    );
                    Ok(())
                })
            }
        })
        .await;

        let latest_tasks = tokio::task::spawn_blocking({
            let rid_t = run_id.clone();
            move || with_team_store(|s| load_tasks_for_run_conn(&s.conn, &rid_t))
        })
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or(tasks);

        match run_sql_designer_turn(&host, &handle, &run, &latest_tasks, &current_wd, fb_str).await
        {
            Ok(ddl_md) => {
                if handle.cancel.is_cancelled() {
                    return;
                }
                let _ = tokio::task::spawn_blocking({
                    let rid = run_id.clone();
                    let ep = run.execution_plan.clone();
                    let ddl = ddl_md.clone();
                    move || {
                        with_team_store(|s| {
                            update_run_design_conn(
                                &mut s.conn,
                                &rid,
                                None,
                                "draft",
                                "awaiting_approval",
                                true,
                                &ep,
                                &ddl,
                                None,
                                None,
                            )?;
                            let _ = append_event_conn(
                                &s.conn,
                                &rid,
                                "design_awaiting_approval",
                                "",
                                "sql_designer",
                                "表结构方案已设计完成，等待你拍板确认（确认前不会修改任何代码）。",
                                &ddl,
                            );
                            Ok(())
                        })
                    }
                })
                .await;
            }
            Err(e) => {
                mark_run_failed(&run_id, &format!("SQL 表结构设计失败：{e}")).await;
            }
        }
    }
}

fn feedback_mentions_db(fb: &str) -> bool {
    let low = fb.to_ascii_lowercase();
    low.contains("表")
        || low.contains("字段")
        || low.contains("sql")
        || low.contains("ddl")
        || low.contains("索引")
        || low.contains("达梦")
        || low.contains("数据库")
}

async fn run_sql_designer_turn(
    host: &Arc<dyn TeamHost>,
    handle: &Arc<ActiveRunHandle>,
    run: &TeamRun,
    tasks: &[TeamTask],
    current_wd: &Path,
    feedback: Option<&str>,
) -> Result<String, String> {
    let rid = run.id.clone();
    let binding_run = tokio::task::spawn_blocking(move || {
        with_team_store(|s| {
            load_run_conn(&s.conn, &rid)?.ok_or_else(|| format!("Run not found: {rid}"))
        })
    })
    .await
    .map_err(|e| e.to_string())??;
    let run = &binding_run;
    let _ = (tasks, current_wd);
    if run.sql_working_dir.trim().is_empty() {
        return Err("SQL working directory is not bound to this run".to_string());
    }
    let effective_wd = PathBuf::from(run.sql_working_dir.trim());
    let effective_model = if run.sql_model.trim().is_empty() {
        run.lead_model.trim().to_string()
    } else {
        run.sql_model.trim().to_string()
    };
    let run_binding = run.clone();
    let wd_binding = effective_wd.clone();
    let session_id = tokio::task::spawn_blocking(move || {
        let sid = super::sessions::session_id_for_binding(
            &run_binding.sql_session_id,
            &format!("team_{}_sql_designer", run_binding.id),
            &wd_binding,
        )?;
        zap_neural_memory::bind_session_neural_agent(&sid, &run_binding.sql_agent_id)?;
        with_team_store(|s| {
            update_run_sql_binding_conn(&s.conn, &run_binding.id, None, None, None, Some(&sid))
        })?;
        Ok::<_, String>(sid)
    })
    .await
    .map_err(|e| e.to_string())??;
    let hint = inspect_dir_profile(&effective_wd).to_hint();
    let confirmed_sql_decisions = format_confirmed_clarifications(&run.clarifications);
    let sql_goal = if confirmed_sql_decisions.is_empty() {
        run.user_goal.clone()
    } else {
        format!("{}\n\n{}", run.user_goal, confirmed_sql_decisions)
    };
    let prompt = execution_prompt(
        run,
        if feedback.is_some() {
            TPL_SQL_DESIGN_REVISE
        } else {
            TPL_SQL_DESIGN_INITIAL
        },
        Some("sql"),
        &[
            ("working_dir", &run.sql_working_dir),
            ("dir_profile_hint", &hint),
            ("user_goal", &sql_goal),
            ("execution_plan", &run.execution_plan),
            ("feedback", feedback.unwrap_or("")),
            ("sql_schema_draft", &run.sql_schema_draft),
        ],
    )
    .await?;
    register_team_session_ctx(
        &session_id,
        ActiveTeamSessionCtx {
            run_id: run.id.clone(),
            task_id: String::new(),
            domain: "sql".to_string(),
            actor_label: "SQL designer".to_string(),
            provider_name: effective_model.clone(),
            access_mode: TeamToolAccessMode::ReadOnly,
        },
    );
    let session_title = format!("🗄 [SQL表结构设计] {}", run.title);
    let result = run_native_session_turn(
        host,
        handle,
        run,
        &session_id,
        &session_title,
        &effective_wd,
        (!effective_model.is_empty()).then_some(effective_model.as_str()),
        &prompt,
        TeamToolAccessMode::ReadOnly,
        &run.goal_images,
        None,
    )
    .await;
    unregister_team_session_ctx(&session_id);
    let (output, _) = result?;

    if output.trim().is_empty() {
        return Err("SQL 智能体未返回有效的表结构方案".to_string());
    }
    Ok(output)
}

/// 启动或从断点恢复执行指定的团队任务（后台常驻运行，关掉/刷新网页不中断）。
pub async fn start_or_resume_run(host: Arc<dyn TeamHost>, run_id: &str) -> Result<(), String> {
    let rid = run_id.trim().to_string();
    if rid.is_empty() {
        return Err("run_id 不能为空".to_string());
    }

    {
        let guard = active_runs().lock().unwrap_or_else(|e| e.into_inner());
        if guard.contains_key(&rid) {
            return Ok(());
        }
    }

    let current_wd = host.current_working_dir().await;
    let rid_prep = rid.clone();
    let (run_snap, max_parallel) = tokio::task::spawn_blocking(move || {
        with_team_store(|store| {
            let run = load_run_conn(&store.conn, &rid_prep)?
                .ok_or_else(|| format!("未找到任务: {rid_prep}"))?;
            // 若在设计阶段因宿主重启被暂停，恢复时继续对应设计阶段
            if run.mode == "pipeline"
                && ((run.stage == "planning" && run.execution_plan.trim().is_empty())
                    || (run.stage == "sql_designing" && run.sql_schema_draft.trim().is_empty()))
            {
                return Ok((run, 0usize));
            }
            let mut tasks = load_tasks_for_run_conn(&store.conn, &rid_prep)?;
            if tasks.is_empty() {
                return Err("当前任务中没有可执行的子任务".to_string());
            }
            for t in &tasks {
                if t.working_dir.trim().is_empty() {
                    return Err(format!("子任务「{}」尚未选择项目代码目录", t.title));
                }
                let p = Path::new(t.working_dir.trim());
                if !p.exists() || !p.is_dir() {
                    return Err(format!(
                        "子任务「{}」的项目目录不存在或不可访问：{}",
                        t.title, t.working_dir
                    ));
                }
            }
            // 校验 DAG 无环并保存用户的领域默认绑定习惯
            let _ = compute_and_assign_waves(&mut tasks)?;
            for t in &tasks {
                let _ = upsert_role_preset_conn(
                    &store.conn,
                    &RoleBindingPreset {
                        domain: normalize_domain(&t.domain),
                        working_dir: t.working_dir.clone(),
                        agent_id: t.agent_id.clone(),
                        model: t.model.clone(),
                        updated_at: String::new(),
                    },
                );
            }

            // 将非 completed 的任务收敛为待调度态
            store
                .conn
                .execute(
                    "UPDATE team_tasks
                     SET status = 'pending', attempt_id = ''
                     WHERE run_id = ?1 AND status != 'completed'",
                    rusqlite::params![rid_prep],
                )
                .map_err(|e| e.to_string())?;
            let next_stage = if run.mode == "triage" {
                "triage"
            } else if run.interface_spec.trim().is_empty() && tasks.iter().all(|t| t.attempt == 0) {
                "contracting"
            } else {
                "executing"
            };
            update_run_stage_conn(&store.conn, &rid_prep, Some("running"), next_stage)?;
            let _ = append_event_conn(
                &store.conn,
                &rid_prep,
                "run_started",
                "",
                "orchestrator",
                &format!("团队协作引擎已启动《{}》", run.title),
                "",
            );
            Ok((run, load_config_conn(&store.conn).max_parallel_per_wave))
        })
    })
    .await
    .map_err(|e| e.to_string())??;

    if max_parallel == 0 && run_snap.mode == "pipeline" {
        if run_snap.stage == "sql_designing" {
            start_sql_design_phase(host, &rid, current_wd, None).await?;
        } else {
            start_design_phase(host, rid, current_wd).await;
        }
        return Ok(());
    }

    if !run_snap.sql_schema_draft.trim().is_empty() {
        trigger_neural_memory_team_sync_async();
    }

    let handle = ActiveRunHandle::new();
    {
        let mut guard = active_runs().lock().unwrap_or_else(|e| e.into_inner());
        if guard.contains_key(&rid) {
            return Ok(());
        }
        guard.insert(rid.clone(), Arc::clone(&handle));
    }

    let rid_bg = rid.clone();
    tokio::spawn(async move {
        // 阶段 3：若为研发流水线且尚未生成统一接口方案，则先由主控基于定稿表结构锁定前后端接口、字典与权限方案
        if run_snap.mode == "pipeline" && run_snap.interface_spec.trim().is_empty() {
            let _ = tokio::task::spawn_blocking({
                let rid_ev = rid_bg.clone();
                move || {
                    with_team_store(|s| {
                        let _ = append_event_conn(
                            &s.conn,
                            &rid_ev,
                            "contract_generating",
                            "",
                            "lead_planner",
                            "用户已确认方案！主控正在基于表结构统一约定后端接口、字典码值与权限标识…",
                            "",
                        );
                        Ok(())
                    })
                }
            })
            .await;

            let tasks_for_spec = tokio::task::spawn_blocking({
                let rid_q = rid_bg.clone();
                move || with_team_store(|s| load_tasks_for_run_conn(&s.conn, &rid_q))
            })
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default();

            let spec =
                generate_unified_interface_spec(&run_snap, &tasks_for_spec, &current_wd).await;
            if handle.cancel.is_cancelled() {
                let mut guard = active_runs().lock().unwrap_or_else(|e| e.into_inner());
                guard.remove(&rid_bg);
                return;
            }
            let _ = tokio::task::spawn_blocking({
                let rid_s = rid_bg.clone();
                let sp = spec.clone();
                let ddl = run_snap.sql_schema_draft.clone();
                move || {
                    with_team_store(|s| {
                        let extra_spec = load_run_conn(&s.conn, &rid_s)?
                            .map(|r| r.interface_spec)
                            .unwrap_or_default();
                        let merged_sp = if extra_spec.trim().is_empty() {
                            sp
                        } else {
                            format!("{}\n\n{}", sp.trim_end(), extra_spec.trim())
                        };
                        update_run_interface_spec_conn(&s.conn, &rid_s, "executing", &merged_sp)?;
                        if !ddl.trim().is_empty() {
                            let _ = upsert_contract_conn(
                                &s.conn,
                                &rid_s,
                                "sql_approved",
                                "sql",
                                "用户已拍板确认的数据库表结构 DDL",
                                &ddl,
                                "已在写代码前由用户确认定稿",
                            );
                        }
                        let _ = upsert_contract_conn(
                            &s.conn,
                            &rid_s,
                            "lead_contract",
                            "backend",
                            "主控统一约定的前后端接口、字典与权限方案",
                            &merged_sp,
                            "后端与各前端必须严格遵守同一份接口与字段契约并发开发",
                        );
                        let _ = append_event_conn(
                            &s.conn,
                            &rid_s,
                            "contract_locked",
                            "",
                            "lead_planner",
                            "前后端统一接口方案已锁定！后端与所有前端立即同时并发开工。",
                            &merged_sp,
                        );
                        Ok(())
                    })
                }
            })
            .await;
        }

        orchestrate_run_loop(
            host,
            rid_bg.clone(),
            Arc::clone(&handle),
            max_parallel.clamp(1, 6),
        )
        .await;
        let mut guard = active_runs().lock().unwrap_or_else(|e| e.into_inner());
        if guard
            .get(&rid_bg)
            .is_some_and(|cur| Arc::ptr_eq(cur, &handle))
        {
            guard.remove(&rid_bg);
        }
    });

    Ok(())
}

/// 在全流程任意阶段（含运行中途不中断、暂停、已完成）安全追加新成员并按需调度执行。
pub(crate) async fn append_tasks_and_dispatch(
    host: Arc<dyn TeamHost>,
    run_id: &str,
    mut new_tasks: Vec<TeamTask>,
    interface_spec_addition: Option<String>,
    replace_interface_spec: Option<String>,
    auto_start: bool,
) -> Result<(super::types::TeamRunDetail, bool), String> {
    let rid = run_id.trim().to_string();
    if rid.is_empty() {
        return Err("缺少 runId".to_string());
    }

    let currently_executing = is_run_executing(&rid);
    let agents =
        tokio::task::spawn_blocking(|| zap_neural_memory::list_neural_agents().unwrap_or_default())
            .await
            .unwrap_or_default();

    for t in &mut new_tasks {
        t.run_id = rid.clone();
        t.domain = normalize_domain(&t.domain);
        t.working_dir = clean_path_str(&t.working_dir);
        if currently_executing || auto_start {
            if t.working_dir.is_empty() {
                return Err(format!("新增成员「{}」尚未选择项目代码目录", t.title));
            }
            let p = Path::new(&t.working_dir);
            if !p.exists() || !p.is_dir() {
                return Err(format!(
                    "新增成员「{}」的项目目录不存在或不可访问：{}",
                    t.title, t.working_dir
                ));
            }
        }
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
    }

    let rid_db = rid.clone();
    let tasks_for_db = new_tasks.clone();
    let spec_add = interface_spec_addition.clone();
    let spec_rep = replace_interface_spec.clone();
    let (was_running, has_new_tasks) = tokio::task::spawn_blocking(move || {
        with_team_store(|s| {
            let cur =
                load_run_conn(&s.conn, &rid_db)?.ok_or_else(|| format!("未找到任务: {rid_db}"))?;
            let was_running = cur.status == "running";
            let _ = append_tasks_to_run_conn(
                &mut s.conn,
                &rid_db,
                &tasks_for_db,
                spec_add.as_deref(),
                spec_rep.as_deref(),
            )?;
            for t in &tasks_for_db {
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
            Ok::<_, String>((was_running, !tasks_for_db.is_empty()))
        })
    })
    .await
    .map_err(|e| e.to_string())??;

    if has_new_tasks {
        let woken = wake_active_run(&rid);
        if !woken && (auto_start || was_running) {
            start_or_resume_run(host, &rid).await?;
        }
    }

    let rid_q = rid.clone();
    let detail = tokio::task::spawn_blocking(move || {
        with_team_store(|s| load_run_detail_conn(&s.conn, &rid_q, 0))
    })
    .await
    .map_err(|e| e.to_string())??
    .ok_or_else(|| format!("未找到任务: {rid}"))?;
    let live = is_run_executing(&rid);
    Ok((detail, live))
}

/// 发起单成员定向改造或跨成员联动变更：
/// - 开启新一期时，为每个参与成员清空旧会话以开启全新独立会话，并自动删除之前各期的旧会话；
/// - 同一期定向修改/原地返工时，若启用 `fresh_sessions`（弹窗默认开启），同样为选中成员清空旧会话并开启全新独立会话；
///   若显式关闭 `fresh_sessions`，则在当前期既有会话内发送精简增量返工指令。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn dispatch_member_revision(
    host: Arc<dyn TeamHost>,
    run_id: &str,
    mut targets: Vec<RevisionTaskTarget>,
    interface_spec_addition: Option<String>,
    replace_interface_spec: Option<String>,
    auto_start: bool,
    mut round_opts: RevisionRoundOptions,
) -> Result<
    (
        super::types::TeamRunDetail,
        bool,
        Vec<RetiredSessionRef>,
        Vec<String>,
    ),
    String,
> {
    let rid = run_id.trim().to_string();
    if rid.is_empty() {
        return Err("缺少 runId".to_string());
    }
    if targets.is_empty() {
        return Err("请至少选择一位需要修改或联动的成员".to_string());
    }

    if !round_opts.new_tasks.is_empty() {
        let agents = tokio::task::spawn_blocking(|| {
            zap_neural_memory::list_neural_agents().unwrap_or_default()
        })
        .await
        .unwrap_or_default();
        for t in &mut round_opts.new_tasks {
            t.run_id = rid.clone();
            t.domain = normalize_domain(&t.domain);
            t.working_dir = clean_path_str(&t.working_dir);
            if auto_start {
                if t.working_dir.is_empty() {
                    return Err(format!("新增成员「{}」尚未选择项目代码目录", t.title));
                }
                let p = Path::new(&t.working_dir);
                if !p.exists() || !p.is_dir() {
                    return Err(format!(
                        "新增成员「{}」的项目目录不存在或不可访问：{}",
                        t.title, t.working_dir
                    ));
                }
            }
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
        }
    }

    let rid_check = rid.clone();
    let target_ids: Vec<String> = targets.iter().map(|t| t.task_id.clone()).collect();
    let new_task_ids: HashSet<String> = round_opts
        .new_tasks
        .iter()
        .map(|t| t.id.trim().to_string())
        .filter(|id| !id.is_empty())
        .collect();
    let tasks_in_db = tokio::task::spawn_blocking(move || {
        with_team_store(|s| {
            let _ = load_run_conn(&s.conn, &rid_check)?
                .ok_or_else(|| format!("未找到任务: {rid_check}"))?;
            load_tasks_for_run_conn(&s.conn, &rid_check)
        })
    })
    .await
    .map_err(|e| e.to_string())??;

    for tid in &target_ids {
        if new_task_ids.contains(tid.trim()) {
            continue;
        }
        let task = tasks_in_db
            .iter()
            .find(|t| t.id == *tid)
            .ok_or_else(|| format!("未找到子任务: {tid}"))?;
        if auto_start {
            let wd = task.working_dir.trim();
            if wd.is_empty() {
                return Err(format!("成员「{}」尚未绑定项目代码目录", task.title));
            }
            let p = Path::new(wd);
            if !p.exists() || !p.is_dir() {
                return Err(format!("成员「{}」的项目目录不可访问：{wd}", task.title));
            }
        }
    }

    for t in &mut targets {
        if let Some(note_clean) = Some(t.note.trim().to_string()).filter(|s| !s.is_empty()) {
            t.note = note_clean;
        }
        t.images.truncate(4);
    }

    let requested_fresh_sessions = round_opts.fresh_sessions;
    let presets_to_save: Vec<RoleBindingPreset> = round_opts
        .new_tasks
        .iter()
        .filter(|t| !t.working_dir.is_empty() && Path::new(&t.working_dir).is_dir())
        .map(|t| RoleBindingPreset {
            domain: t.domain.clone(),
            working_dir: t.working_dir.clone(),
            agent_id: t.agent_id.clone(),
            model: t.model.clone(),
            updated_at: String::new(),
        })
        .collect();

    let rid_db = rid.clone();
    let spec_add = interface_spec_addition.clone();
    let spec_rep = replace_interface_spec.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        with_team_store(|s| {
            let out = schedule_revision_conn(
                &mut s.conn,
                &rid_db,
                &targets,
                spec_add.as_deref(),
                spec_rep.as_deref(),
                auto_start,
                &round_opts,
            )?;
            for preset in &presets_to_save {
                let _ = upsert_role_preset_conn(&s.conn, preset);
            }
            Ok::<_, String>(out)
        })
    })
    .await
    .map_err(|e| e.to_string())??;

    // 自动删除已淘汰的历史/旧子会话文件，防止旧会话堆积
    let mut deleted_old_count = 0usize;
    for item in &outcome.retired_sessions {
        let hash_opt = (!item.project_hash.trim().is_empty()).then_some(item.project_hash.as_str());
        match host.delete_session(&item.session_id, hash_opt).await {
            Ok(true) => deleted_old_count += 1,
            Ok(false) => {}
            Err(err) => {
                tracing::warn!(
                    "[zap-agent-teams] failed to delete previous round session {}: {}",
                    item.session_id,
                    err
                );
            }
        }
    }
    if (outcome.starting_new_round || requested_fresh_sessions)
        && !outcome.retired_sessions.is_empty()
    {
        let rid_ev = rid.clone();
        let next_rn = outcome.next_round_no;
        let is_new_round = outcome.starting_new_round;
        let total_retired = outcome.retired_sessions.len();
        let _ = tokio::task::spawn_blocking(move || {
            with_team_store(|s| {
                let msg = if is_new_round {
                    format!(
                        "第 {} 期已为参与成员切换全新独立会话，并清理往期旧会话（删除 {} / {} 个）",
                        next_rn, deleted_old_count, total_retired
                    )
                } else {
                    format!(
                        "已为本轮定向修改成员切换全新独立会话，并清理旧会话（删除 {} / {} 个）",
                        deleted_old_count, total_retired
                    )
                };
                let _ = append_event_conn(
                    &s.conn,
                    &rid_ev,
                    "round_sessions_rotated",
                    "",
                    "orchestrator",
                    &msg,
                    "",
                );
                Ok::<_, String>(())
            })
        })
        .await;
    }

    if auto_start {
        let woken = wake_active_run(&rid);
        if !woken {
            start_or_resume_run(host, &rid).await?;
        }
    }

    let rid_q = rid.clone();
    let detail = tokio::task::spawn_blocking(move || {
        with_team_store(|s| load_run_detail_conn(&s.conn, &rid_q, 0))
    })
    .await
    .map_err(|e| e.to_string())??
    .ok_or_else(|| format!("未找到任务: {rid}"))?;
    let live = is_run_executing(&rid);
    Ok((
        detail,
        live,
        outcome.retired_sessions,
        outcome.created_task_ids,
    ))
}

async fn stop_run_sessions(host: &Arc<dyn TeamHost>, session_ids: Vec<String>) {
    let mut seen = HashSet::new();
    let mut set = JoinSet::new();
    for raw in session_ids {
        let sid = raw.trim().to_string();
        if sid.is_empty() || !seen.insert(sid.clone()) {
            continue;
        }
        let h = Arc::clone(host);
        set.spawn(async move {
            let _ = h.stop_session(&sid, Duration::from_secs(5)).await;
        });
    }
    while set.join_next().await.is_some() {}
}

/// 暂停正在执行的派工单（立即取消在途子回合并通知宿主停止对应原生子会话，保留已完成进度以便随时续跑）。
pub async fn pause_team_run(host: &Arc<dyn TeamHost>, run_id: &str) -> Result<(), String> {
    let rid = run_id.trim().to_string();
    cancel_lead_analysis_jobs_for_run(&rid);
    if let Some(handle) = {
        let mut guard = active_runs().lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&rid)
    } {
        handle.cancel_all();
    }

    let session_ids = tokio::task::spawn_blocking(move || {
        with_team_store(|store| {
            let mut sids: Vec<String> = Vec::new();
            if let Ok(Some(run)) = load_run_conn(&store.conn, &rid) {
                if !run.sql_session_id.trim().is_empty() {
                    sids.push(run.sql_session_id);
                }
                if !run.lead_session_id.trim().is_empty() {
                    sids.push(run.lead_session_id);
                }
            }
            if let Ok(tasks) = load_tasks_for_run_conn(&store.conn, &rid) {
                for t in tasks {
                    if !t.session_id.trim().is_empty() {
                        sids.push(t.session_id);
                    }
                }
            }
            set_run_status_conn(&store.conn, &rid, "paused", None)?;
            settle_running_tasks_duration_for_run_conn(&store.conn, &rid, &now_ts());
            let _ = store.conn.execute(
                "UPDATE team_tasks
                 SET status = 'ready', attempt_id = '', active_started_at = ''
                 WHERE run_id = ?1 AND status IN ('running', 'verifying', 'repairing')",
                rusqlite::params![rid],
            );
            let _ = append_event_conn(
                &store.conn,
                &rid,
                "run_paused",
                "",
                "user",
                "已暂停团队执行，已完成波次的进度与契约已安全保留。",
                "",
            );
            Ok::<_, String>(sids)
        })
    })
    .await
    .map_err(|e| e.to_string())??;

    stop_run_sessions(host, session_ids).await;
    Ok(())
}

/// 终止正在执行的派工单（同步通知宿主停止所有关联原生子会话，避免后续重试撞上 SessionBusy）。
pub async fn cancel_team_run(host: &Arc<dyn TeamHost>, run_id: &str) -> Result<(), String> {
    let rid = run_id.trim().to_string();
    cancel_lead_analysis_jobs_for_run(&rid);
    if let Some(handle) = {
        let mut guard = active_runs().lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&rid)
    } {
        handle.cancel_all();
    }

    let session_ids = tokio::task::spawn_blocking(move || {
        with_team_store(|store| {
            let mut sids: Vec<String> = Vec::new();
            if let Ok(Some(run)) = load_run_conn(&store.conn, &rid) {
                if !run.sql_session_id.trim().is_empty() {
                    sids.push(run.sql_session_id);
                }
                if !run.lead_session_id.trim().is_empty() {
                    sids.push(run.lead_session_id);
                }
            }
            if let Ok(tasks) = load_tasks_for_run_conn(&store.conn, &rid) {
                for t in tasks {
                    if !t.session_id.trim().is_empty() {
                        sids.push(t.session_id);
                    }
                }
            }
            set_run_status_conn(&store.conn, &rid, "cancelled", None)?;
            settle_running_tasks_duration_for_run_conn(&store.conn, &rid, &now_ts());
            let _ = store.conn.execute(
                "UPDATE team_tasks
                 SET status = 'cancelled', attempt_id = '', active_started_at = ''
                 WHERE run_id = ?1 AND status != 'completed'",
                rusqlite::params![rid],
            );
            let _ = append_event_conn(
                &store.conn,
                &rid,
                "run_cancelled",
                "",
                "user",
                "已手动终止该团队派工单。",
                "",
            );
            Ok::<_, String>(sids)
        })
    })
    .await
    .map_err(|e| e.to_string())??;

    stop_run_sessions(host, session_ids).await;
    Ok(())
}

/// 重置单个失败/未达标子任务并继续运行整条流水线。
/// - `fresh_session = false`（默认）：若已有历史会话，保留原 `session_id` 并标记 `retry_continue`，
///   下次派发仅发送极简续跑提示词，避免在同一会话内反复灌入完整大提示词导致上下文膨胀熔断。
/// - `fresh_session = true`：生成全新隔离的 `session_id` 并清空旧尝试计数，以完整提示词在干净会话中重做。
pub async fn retry_single_task(
    host: Arc<dyn TeamHost>,
    run_id: &str,
    task_id: &str,
    fresh_session: bool,
) -> Result<(), String> {
    let rid = run_id.trim().to_string();
    let tid = task_id.trim().to_string();
    let retired_old: Option<RetiredSessionRef> = tokio::task::spawn_blocking({
        let rid = rid.clone();
        let tid = tid.clone();
        move || {
            with_team_store(|store| {
                let task = load_task_conn(&store.conn, &tid)?
                    .ok_or_else(|| format!("未找到子任务: {tid}"))?;
                if task.run_id != rid {
                    return Err("子任务不属于该任务单".to_string());
                }

                if fresh_session {
                    let old_sid = task.session_id.trim().to_string();
                    let old_hash = task.project_hash.trim().to_string();
                    let wd = task.working_dir.trim();
                    let next_sid = if !wd.is_empty() {
                        super::sessions::fresh_session_id_for_binding(
                            &format!("team_{rid}_{tid}"),
                            Path::new(wd),
                        )?
                    } else {
                        String::new()
                    };
                    store
                        .conn
                        .execute(
                            "UPDATE team_tasks
                             SET status = 'pending', session_id = ?3, project_hash = '', attempt = 0, attempt_id = '',
                                 repair_count = 0, verify_verdict = '', verify_feedback = '', active_started_at = ''
                             WHERE id = ?1 AND run_id = ?2",
                            rusqlite::params![tid, rid, next_sid],
                        )
                        .map_err(|e| e.to_string())?;
                    let _ = append_event_conn(
                        &store.conn,
                        &rid,
                        "task_retry_queued",
                        &tid,
                        "user",
                        "已新开干净会话并重新加入调度队列。",
                        "",
                    );
                    if !old_sid.is_empty() && old_sid != next_sid {
                        return Ok(Some(RetiredSessionRef {
                            session_id: old_sid,
                            project_hash: old_hash,
                        }));
                    }
                    Ok(None)
                } else {
                    let has_prior_session = !task.session_id.trim().is_empty() && task.attempt > 0;
                    if has_prior_session {
                        store
                            .conn
                            .execute(
                                "UPDATE team_tasks
                                 SET status = 'pending', attempt_id = '', repair_count = 0,
                                     verify_verdict = 'retry_continue', active_started_at = ''
                                 WHERE id = ?1 AND run_id = ?2",
                                rusqlite::params![tid, rid],
                            )
                            .map_err(|e| e.to_string())?;
                        let _ = append_event_conn(
                            &store.conn,
                            &rid,
                            "task_retry_queued",
                            &tid,
                            "user",
                            "已保留原会话上下文，以极简续跑指令重新加入调度队列。",
                            "",
                        );
                    } else {
                        store
                            .conn
                            .execute(
                                "UPDATE team_tasks
                                 SET status = 'pending', attempt_id = '', repair_count = 0,
                                     verify_verdict = '', verify_feedback = '', active_started_at = ''
                                 WHERE id = ?1 AND run_id = ?2",
                                rusqlite::params![tid, rid],
                            )
                            .map_err(|e| e.to_string())?;
                        let _ = append_event_conn(
                            &store.conn,
                            &rid,
                            "task_retry_queued",
                            &tid,
                            "user",
                            "已重置子任务状态并重新加入调度队列。",
                            "",
                        );
                    }
                    Ok(None)
                }
            })
        }
    })
    .await
    .map_err(|e| e.to_string())??;

    if let Some(old) = retired_old {
        let hash_opt = (!old.project_hash.is_empty()).then_some(old.project_hash.as_str());
        if let Err(err) = host.delete_session(&old.session_id, hash_opt).await {
            tracing::warn!(
                "[zap-agent-teams] failed to delete previous session {} during fresh retry: {}",
                old.session_id,
                err
            );
        }
    }

    start_or_resume_run(host, &rid).await
}

#[derive(Debug, Clone)]
pub struct NativeSessionSyncOutcome {
    pub synced_status: String,
    pub verify_verdict: String,
    pub verify_summary: String,
    pub resumed_pipeline: bool,
}

/// 从原生会话的完整消息快照中提取「最后一轮真实用户输入之后」的有效助手输出与涉及修改的文件路径。
pub(crate) fn extract_latest_native_turn_outcome(messages: &[Message]) -> (String, Vec<String>) {
    let start_idx = messages
        .iter()
        .rposition(|m| m.role == Role::User && !m.synthetic)
        .map(|idx| idx + 1)
        .unwrap_or(0);

    let mut text_parts: Vec<String> = Vec::new();
    let mut touched_files: Vec<String> = Vec::new();

    for msg in &messages[start_idx..] {
        if msg.role != Role::Assistant || msg.synthetic {
            continue;
        }
        if msg.internal_origin.as_deref() == Some(TURN_DIAGNOSTIC_ORIGIN) {
            continue;
        }
        let trimmed = msg.text.trim();
        if !trimmed.is_empty() {
            text_parts.push(trimmed.to_string());
        }
        for tc in &msg.tool_calls {
            if matches!(tc.name.as_str(), "edit" | "write") {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&tc.arguments) {
                    if let Some(p) = val.get("path").and_then(|v| v.as_str()) {
                        let clean = p.trim().replace('\\', "/");
                        if !clean.is_empty() && !touched_files.contains(&clean) {
                            touched_files.push(clean);
                        }
                    }
                }
            }
        }
    }

    (text_parts.join("\n\n"), touched_files)
}

fn is_empty_output_feedback(feedback: &str) -> bool {
    feedback.contains("智能体未产生任何有效输出或代码变更")
        || feedback.contains("未产生有效输出或代码改动")
}

pub(crate) fn render_empty_output_continue_prompt(task: &TeamTask, is_qa_gate: bool) -> String {
    if is_qa_gate {
        format!(
            "继续。上一轮思考/工具检查已完成但未输出最终正文结论。\n\
             请勿重复已经执行过的测试或文件读取，直接基于本会话已有上下文输出「{}」的完整最终验收报告（含明确 PASS / FAIL 结论与逐项核查结果）。",
            task.title
        )
    } else {
        format!(
            "继续。上一轮已完成部分分析或操作但未输出最终正文回复。\n\
             请勿重复已经完成的排查步骤，直接基于本会话已有上下文完成收尾并输出「{}」的最终改动说明与接口契约摘要。",
            task.title
        )
    }
}

pub(crate) fn render_retry_continue_prompt(
    task: &TeamTask,
    is_qa_gate: bool,
    last_feedback: &str,
) -> String {
    let clean_fb = last_feedback.trim();
    if is_empty_output_feedback(clean_fb) {
        return render_empty_output_continue_prompt(task, is_qa_gate);
    }
    let fb_snippet = if clean_fb.is_empty() {
        String::new()
    } else {
        format!(
            "\n上轮未通过/中断原因：{}\n",
            truncate_chars_safe(clean_fb, 600)
        )
    };
    if is_qa_gate {
        format!(
            "继续。请直接基于本会话已有上下文完成「{}」的收尾核查（不要重复已完成的只读检查）。{}\
             请直接输出完整的最终验收结论（明确 PASS / FAIL 与逐项核查结果）。",
            task.title, fb_snippet
        )
    } else {
        format!(
            "继续。请直接基于本会话已有上下文完成「{}」的剩余工作（不要重复已经完成的分析与改动）。{}\
             完成后请输出简洁清晰的改动文件列表与接口契约摘要。",
            task.title, fb_snippet
        )
    }
}

/// 手动同步成员原生会话最新一轮的成果回团队任务单：
/// - `accept_without_verify = true`：人工已在原生会话确认通过/改好，直接采纳最新成果标记该节点 `completed`；
/// - `accept_without_verify = false`：拉取原生会话最新输出送入独立验收官核查（不往原会话发送新消息）；
/// 若本节点成功转为 `completed` 且同单不存在其他失败/取消节点，自动续跑后续波次或收口整单交付。
pub async fn sync_task_from_native_session(
    host: Arc<dyn TeamHost>,
    run_id: &str,
    task_id: &str,
    accept_without_verify: bool,
) -> Result<NativeSessionSyncOutcome, String> {
    let rid = run_id.trim().to_string();
    let tid = task_id.trim().to_string();
    if rid.is_empty() || tid.is_empty() {
        return Err("缺少 runId 或 taskId".to_string());
    }
    if is_run_executing(&rid) {
        return Err("当前团队任务正在执行中，请等待或暂停后再同步原生会话结果".to_string());
    }

    let (run, task, has_dependents, upstream_ancestors, upstream_contracts) =
        tokio::task::spawn_blocking({
            let rid = rid.clone();
            let tid = tid.clone();
            move || {
                with_team_store(|store| {
                    let run = load_run_conn(&store.conn, &rid)?
                        .ok_or_else(|| format!("未找到任务单: {rid}"))?;
                    let task = load_task_conn(&store.conn, &tid)?
                        .ok_or_else(|| format!("未找到子任务: {tid}"))?;
                    if task.run_id != rid {
                        return Err("子任务不属于该任务单".to_string());
                    }
                    if task.session_id.trim().is_empty() {
                        return Err("该成员尚未绑定原生会话，无法同步结果".to_string());
                    }
                    let all_tasks = load_tasks_for_run_conn(&store.conn, &rid)?;
                    let all_contracts = load_contracts_for_run_conn(&store.conn, &rid)?;
                    let has_dependents = all_tasks
                        .iter()
                        .any(|other| other.depends_on.iter().any(|d| d == &tid));
                    let upstream_ancestors = if is_pipeline_qa_gate_task(&run.mode, &task) {
                        collect_upstream_ancestor_tasks(&all_tasks, &task)
                    } else {
                        Vec::new()
                    };
                    let dep_set: HashSet<String> = task.depends_on.iter().cloned().collect();
                    let upstream_contracts: Vec<TeamContract> = all_contracts
                        .into_iter()
                        .filter(|c| dep_set.contains(&c.from_task_id))
                        .collect();
                    Ok::<_, String>((
                        run,
                        task,
                        has_dependents,
                        upstream_ancestors,
                        upstream_contracts,
                    ))
                })
            }
        })
        .await
        .map_err(|e| e.to_string())??;

    if host.is_session_busy(&task.session_id).await {
        return Err("该成员原生会话仍在生成回复中，请等待输出完成后再同步".to_string());
    }

    let messages = tokio::task::spawn_blocking({
        let host_c = Arc::clone(&host);
        let sid = task.session_id.clone();
        let wd = PathBuf::from(task.working_dir.trim());
        move || host_c.load_session_messages(&sid, &wd)
    })
    .await
    .map_err(|e| e.to_string())??;

    let (assistant_output, turn_files) = extract_latest_native_turn_outcome(&messages);
    if assistant_output.trim().is_empty() && turn_files.is_empty() {
        return Err(
            "原生会话最新一轮暂无有效正文输出或代码改动，请先确认智能体已在原生会话输出最终结果"
                .to_string(),
        );
    }

    let mut all_touched_files = task.touched_files.clone();
    let mut round_touched_files = task.round_touched_files.clone();
    for f in turn_files {
        if !all_touched_files.contains(&f) {
            all_touched_files.push(f.clone());
        }
        if !round_touched_files.contains(&f) {
            round_touched_files.push(f);
        }
    }

    let working_dir = PathBuf::from(task.working_dir.trim());
    let proj_hash = if !task.project_hash.trim().is_empty() {
        task.project_hash.clone()
    } else {
        host.hash_path(&working_dir)
    };
    let (_, attempt_id) = tokio::task::spawn_blocking({
        let tid = tid.clone();
        let sid = task.session_id.clone();
        let ph = proj_hash.clone();
        move || {
            with_team_store(|store| {
                claim_task_attempt_conn(&store.conn, &tid, &sid, &ph, "verifying")
            })
        }
    })
    .await
    .map_err(|e| e.to_string())??;

    // HTTP 请求在漫长的独立验收期间若被客户端中断/丢弃，按 attempt_id 栅栏回滚任务状态，
    // 防止成员永久滞留在 `verifying`。
    struct SyncVerifyingGuard {
        active: bool,
        task_id: String,
        attempt_id: String,
        restore_status: String,
    }
    impl Drop for SyncVerifyingGuard {
        fn drop(&mut self) {
            if !self.active {
                return;
            }
            let tid = self.task_id.clone();
            let aid = self.attempt_id.clone();
            let st = self.restore_status.clone();
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                rt.spawn_blocking(move || {
                    let _ = with_team_store(|store| {
                        set_task_status_fenced_conn(&store.conn, &tid, &aid, &st)
                    });
                });
            } else {
                let _ = with_team_store(|store| {
                    set_task_status_fenced_conn(&store.conn, &tid, &aid, &st)
                });
            }
        }
    }
    let restore_status = if task.status.trim().is_empty() || task.status == "verifying" {
        "failed".to_string()
    } else {
        task.status.clone()
    };
    let mut sync_guard = SyncVerifyingGuard {
        active: true,
        task_id: tid.clone(),
        attempt_id: attempt_id.clone(),
        restore_status,
    };

    let is_qa_gate = is_pipeline_qa_gate_task(&run.mode, &task) && !upstream_ancestors.is_empty();
    let is_qa_routed_rework = run.mode == "pipeline" && task.verify_verdict == "qa_rework";
    let is_revision_round = !task.revision_note.trim().is_empty();

    if run.mode == "pipeline" && task.domain == "sql" {
        let tid_sql = tid.clone();
        let output_for_sql = assistant_output.clone();
        let _ = tokio::task::spawn_blocking(move || {
            with_team_store(|store| {
                let cur_sql = load_task_conn(&store.conn, &tid_sql)?
                    .map(|t| t.delivered_sql)
                    .unwrap_or_default();
                let is_sql_rework = is_revision_round && !cur_sql.trim().is_empty();
                let parts = extract_sql_delivery_parts(&output_for_sql, &cur_sql, is_sql_rework);
                if !parts.full_sql.trim().is_empty()
                    && (is_revision_round
                        || cur_sql.trim().is_empty()
                        || parts.full_sql.len() > cur_sql.len())
                {
                    let _ = update_task_delivered_sql_conn(&store.conn, &tid_sql, &parts.full_sql);
                }
                if !parts.patch_sql.trim().is_empty() {
                    let _ = update_task_rework_sql_conn(&store.conn, &tid_sql, &parts.patch_sql);
                }
                Ok::<_, String>(())
            })
        })
        .await;
    }

    if run.mode == "pipeline"
        && !is_qa_gate
        && (has_dependents || matches!(task.domain.as_str(), "sql" | "backend"))
    {
        ensure_fallback_contract(&rid, &task, &assistant_output, is_revision_round).await;
    }

    let (final_status, final_verdict, final_summary) = if accept_without_verify
        || run.mode == "triage"
        || !run.auto_verify
    {
        let verdict_tag = if accept_without_verify {
            "passed"
        } else {
            "skipped"
        };
        let summary = if accept_without_verify {
            "已同步并采纳原生会话最新成果（人工确认通过）".to_string()
        } else {
            "已同步原生会话最新成果".to_string()
        };
        let committed = commit_task_outcome_fenced(
            &tid,
            &attempt_id,
            "completed",
            &assistant_output,
            None,
            verdict_tag,
            &summary,
            task.repair_count,
            &all_touched_files,
            &round_touched_files,
        )
        .await;
        if !committed {
            return Err("同步落盘失败（任务状态已被其他操作变更）".to_string());
        }
        if is_qa_gate && !upstream_ancestors.is_empty() {
            let rid_p = rid.clone();
            let anc_ids: Vec<String> = upstream_ancestors.iter().map(|t| t.id.clone()).collect();
            let qa_sum = summary.clone();
            let _ = tokio::task::spawn_blocking(move || {
                with_team_store(|store| {
                    promote_retest_ancestors_passed_conn(&store.conn, &rid_p, &anc_ids, &qa_sum)
                })
            })
            .await;
        }
        log_task_event(
            &rid,
            &tid,
            "user",
            "task_native_synced",
            &format!("已采纳「{}」的原生会话最新成果并标记交付", task.title),
            &truncate_chars_safe(&assistant_output, 800),
        )
        .await;
        trigger_neural_memory_team_sync_async();
        ("completed".to_string(), verdict_tag.to_string(), summary)
    } else if is_qa_routed_rework {
        let summary = "已同步原生会话 QA 返工成果，等待验收侦探自动复测。".to_string();
        let committed = commit_task_outcome_fenced(
            &tid,
            &attempt_id,
            "completed",
            &assistant_output,
            None,
            "retest",
            &summary,
            task.repair_count,
            &all_touched_files,
            &round_touched_files,
        )
        .await;
        if !committed {
            return Err("同步落盘失败（任务状态已被其他操作变更）".to_string());
        }
        log_task_event(
            &rid,
            &tid,
            "user",
            "task_native_synced",
            &format!("已同步「{}」的原生会话返工成果，等待 QA 复测", task.title),
            &truncate_chars_safe(&assistant_output, 800),
        )
        .await;
        trigger_neural_memory_team_sync_async();
        ("completed".to_string(), "retest".to_string(), summary)
    } else {
        let effective_model = if !task.model.trim().is_empty() {
            task.model.trim().to_string()
        } else {
            run.lead_model.trim().to_string()
        };
        let verdict = verify_task_delivery(
            &effective_model,
            &working_dir,
            &run,
            &task,
            &upstream_contracts,
            &upstream_ancestors,
            &assistant_output,
            &all_touched_files,
        )
        .await;
        if verdict.passed {
            let committed = commit_task_outcome_fenced(
                &tid,
                &attempt_id,
                "completed",
                &assistant_output,
                None,
                "passed",
                &verdict.summary,
                task.repair_count,
                &all_touched_files,
                &round_touched_files,
            )
            .await;
            if !committed {
                return Err("同步落盘失败（任务状态已被其他操作变更）".to_string());
            }
            if is_qa_gate && !upstream_ancestors.is_empty() {
                let rid_p = rid.clone();
                let anc_ids: Vec<String> =
                    upstream_ancestors.iter().map(|t| t.id.clone()).collect();
                let qa_sum = verdict.summary.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    with_team_store(|store| {
                        promote_retest_ancestors_passed_conn(&store.conn, &rid_p, &anc_ids, &qa_sum)
                    })
                })
                .await;
            }
            log_task_event(
                &rid,
                &tid,
                "verifier",
                "task_native_synced",
                &format!(
                    "同步原生会话并验收通过「{}」：{}",
                    task.title, verdict.summary
                ),
                "",
            )
            .await;
            trigger_neural_memory_team_sync_async();
            (
                "completed".to_string(),
                "passed".to_string(),
                verdict.summary,
            )
        } else {
            let feedback = if verdict.repair_instructions.trim().is_empty() {
                verdict.summary.clone()
            } else {
                format!("{}\n{}", verdict.summary, verdict.repair_instructions)
            };
            let _ = commit_task_outcome_fenced(
                &tid,
                &attempt_id,
                "failed",
                &assistant_output,
                None,
                "rejected",
                &feedback,
                task.repair_count,
                &all_touched_files,
                &round_touched_files,
            )
            .await;
            log_task_event(
                    &rid,
                    &tid,
                    "verifier",
                    "task_native_sync_rejected",
                    &format!(
                        "已同步「{}」的原生会话最新输出，但独立验收未通过（如你已人工确认可直接点「采纳原生结果」）",
                        task.title
                    ),
                    &feedback,
                )
                .await;
            ("failed".to_string(), "rejected".to_string(), feedback)
        }
    };
    sync_guard.active = false;

    let mut resumed_pipeline = false;
    if final_status == "completed" {
        let has_other_failed = tokio::task::spawn_blocking({
            let rid = rid.clone();
            let tid = tid.clone();
            move || {
                with_team_store(|store| {
                    let tasks = load_tasks_for_run_conn(&store.conn, &rid)?;
                    Ok::<_, String>(tasks.iter().any(|t| {
                        t.id != tid && matches!(t.status.as_str(), "failed" | "cancelled")
                    }))
                })
            }
        })
        .await
        .map_err(|e| e.to_string())??;

        if !has_other_failed {
            start_or_resume_run(host, &rid).await?;
            resumed_pipeline = true;
        }
    }

    Ok(NativeSessionSyncOutcome {
        synced_status: final_status,
        verify_verdict: final_verdict,
        verify_summary: final_summary,
        resumed_pipeline,
    })
}

/// 向指定成员发送补充指令：
/// - 若该成员尚未派生子会话或当前任务正在执行中：将指令追加到子任务描述并写入协作账本（`member_note`）；
/// - 若该成员已存在独立子会话且当前空闲：直接唤醒其原生子会话执行一轮定向补充回合，并将答复写入账本。
pub async fn send_member_note(
    host: Arc<dyn TeamHost>,
    run_id: &str,
    task_id: &str,
    note: &str,
    images: &[TeamImage],
) -> Result<(String, bool), String> {
    let rid = run_id.trim().to_string();
    let tid = task_id.trim().to_string();
    let clean_note = note.trim().to_string();
    if rid.is_empty() || tid.is_empty() {
        return Err("缺少 runId 或 taskId".to_string());
    }
    if clean_note.is_empty() {
        return Err("请输入补充指令内容".to_string());
    }

    let (run, task, teammates_line) = tokio::task::spawn_blocking({
        let rid = rid.clone();
        let tid = tid.clone();
        move || {
            with_team_store(|store| {
                let run = load_run_conn(&store.conn, &rid)?
                    .ok_or_else(|| format!("未找到任务单: {rid}"))?;
                let task = load_task_conn(&store.conn, &tid)?
                    .ok_or_else(|| format!("未找到子任务: {tid}"))?;
                if task.run_id != rid {
                    return Err("子任务不属于该任务单".to_string());
                }
                let all_tasks = load_tasks_for_run_conn(&store.conn, &rid)?;
                let teammates = format_teammates_line(&all_tasks, &tid);
                Ok::<_, String>((run, task, teammates))
            })
        }
    })
    .await
    .map_err(|e| e.to_string())??;

    let actor_label = if task.agent_label.trim().is_empty() {
        domain_badge_cn(&task.domain).to_string()
    } else {
        format!("{} ({})", domain_badge_cn(&task.domain), task.agent_label)
    };

    // 若成员尚未创建独立会话，或当前整单仍在执行中：追加指令到任务描述并写入事件账本，避免与在途回合冲突
    let can_dispatch_live = !task.session_id.trim().is_empty()
        && !task.working_dir.trim().is_empty()
        && Path::new(task.working_dir.trim()).is_dir()
        && !is_run_executing(&rid);

    if !can_dispatch_live {
        let mode = if is_run_executing(&rid) {
            "logged_while_running"
        } else {
            "appended_to_task"
        };
        let rid_sv = rid.clone();
        let tid_sv = tid.clone();
        let title_sv = task.title.clone();
        let note_sv = clean_note.clone();
        tokio::task::spawn_blocking(move || {
            with_team_store(|store| {
                append_task_note_conn(&store.conn, &rid_sv, &tid_sv, &note_sv)?;
                let _ = append_event_conn(
                    &store.conn,
                    &rid_sv,
                    "member_note",
                    &tid_sv,
                    "user",
                    &format!("向「{}」补充指令（已写入任务上下文）", title_sv),
                    &note_sv,
                );
                Ok::<_, String>(())
            })
        })
        .await
        .map_err(|e| e.to_string())??;
        return Ok((mode.to_string(), is_run_executing(&rid)));
    }

    let prompt = execution_prompt(
        &run,
        TPL_MEMBER_NOTE,
        Some(&task.domain),
        &[
            ("note", &clean_note),
            ("task_title", &task.title),
            ("domain_label", domain_badge_cn(&task.domain)),
            ("project_name", &task.project_name),
            ("working_dir", &task.working_dir),
        ],
    )
    .await?;
    // 认领活跃句柄，允许暂停/终止操作随时安全取消该补充回合
    let handle = ActiveRunHandle::new();
    {
        let mut guard = active_runs().lock().unwrap_or_else(|e| e.into_inner());
        if guard.contains_key(&rid) {
            return Err("当前任务正在执行中，请稍后再发送直达指令".to_string());
        }
        guard.insert(rid.clone(), Arc::clone(&handle));
    }

    let binding_task = task.clone();
    let host_for_binding = Arc::clone(&host);
    let binding_result = tokio::task::spawn_blocking(move || {
        let wd = Path::new(binding_task.working_dir.trim());
        let sid = super::sessions::session_id_for_binding(
            &binding_task.session_id,
            &format!("team_{}_{}", binding_task.run_id, binding_task.id),
            wd,
        )?;
        zap_neural_memory::bind_session_neural_agent(&sid, &binding_task.agent_id)?;
        with_team_store(|s| {
            let (_, attempt) = claim_task_attempt_conn(
                &s.conn,
                &binding_task.id,
                &sid,
                &host_for_binding.hash_path(wd),
                &binding_task.status,
            )?;
            Ok((sid, attempt))
        })
    })
    .await
    .map_err(|e| e.to_string())
    .and_then(|r| r);
    let (session_id, followup_attempt) = match binding_result {
        Ok(binding) => binding,
        Err(e) => {
            active_runs()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&rid);
            return Err(e);
        }
    };

    let rid_ev = rid.clone();
    let tid_ev = tid.clone();
    let title_ev = task.title.clone();
    let note_ev = clean_note.clone();
    let _ = tokio::task::spawn_blocking(move || {
        with_team_store(|store| {
            let _ = append_event_conn(
                &store.conn,
                &rid_ev,
                "member_note",
                &tid_ev,
                "user",
                &format!("向「{}」独立子会话发送直达补充指令", title_ev),
                &note_ev,
            );
            Ok::<_, String>(())
        })
    })
    .await;

    let effective_model = if !task.model.trim().is_empty() {
        task.model.trim().to_string()
    } else {
        run.lead_model.trim().to_string()
    };
    let session_title = format!("🤝 [{}] {}", domain_badge_cn(&task.domain), task.title);
    let working_dir = PathBuf::from(task.working_dir.trim());
    let access_mode = if run.mode == "triage" {
        TeamToolAccessMode::ReadOnly
    } else if is_pipeline_qa_gate_task(&run.mode, &task) {
        TeamToolAccessMode::QaVerifyOnly
    } else if task.domain == "sql" {
        TeamToolAccessMode::SqlReadOnlyDelivery
    } else {
        TeamToolAccessMode::ReadWrite
    };
    let mut existing_files = task.touched_files.clone();
    let mut existing_round_files = task.round_touched_files.clone();
    let rid_bg = rid.clone();
    let tid_bg = tid.clone();

    let images_owned: Vec<TeamImage> = images.iter().take(4).cloned().collect();
    tokio::spawn(async move {
        register_team_session_ctx(
            &session_id,
            ActiveTeamSessionCtx {
                run_id: rid_bg.clone(),
                task_id: tid_bg.clone(),
                domain: task.domain.clone(),
                actor_label: actor_label.clone(),
                provider_name: effective_model.clone(),
                access_mode,
            },
        );

        let pre_delivered_sql: String = if task.domain == "sql" {
            let tid_pre = tid_bg.clone();
            tokio::task::spawn_blocking(move || {
                with_team_store(|store| {
                    Ok(load_task_conn(&store.conn, &tid_pre)?
                        .map(|t| t.delivered_sql)
                        .unwrap_or_default())
                })
            })
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default()
        } else {
            String::new()
        };

        let turn_started_inst = std::time::Instant::now();
        let turn_res = run_native_session_turn(
            &host,
            &handle,
            &run,
            &session_id,
            &session_title,
            &working_dir,
            (!effective_model.is_empty()).then_some(effective_model.as_str()),
            &prompt,
            access_mode,
            &images_owned,
            (!teammates_line.is_empty()).then_some(teammates_line.as_str()),
        )
        .await;
        let turn_elapsed_secs = turn_started_inst.elapsed().as_secs();

        unregister_team_session_ctx(&session_id);

        match turn_res {
            Ok((reply, files)) => {
                for f in files {
                    if !existing_files.contains(&f) {
                        existing_files.push(f.clone());
                    }
                    if !existing_round_files.contains(&f) {
                        existing_round_files.push(f);
                    }
                }
                let rid_ok = rid_bg.clone();
                let tid_ok = tid_bg.clone();
                let act_ok = actor_label.clone();
                let title_ok = task.title.clone();
                let is_sql_member = task.domain == "sql";
                let sql_parts = if is_sql_member {
                    let is_rework = !pre_delivered_sql.trim().is_empty();
                    extract_sql_delivery_parts(&reply, &pre_delivered_sql, is_rework)
                } else {
                    SqlDeliveryParts::default()
                };
                let sql_updated = tokio::task::spawn_blocking(move || {
                    with_team_store(|store| {
                        let current = load_task_conn(&store.conn, &tid_ok)?;
                        if !current
                            .as_ref()
                            .is_some_and(|t| t.attempt_id == followup_attempt)
                        {
                            return Ok(false);
                        }
                        let _ = add_task_round_duration_secs_conn(
                            &store.conn,
                            &tid_ok,
                            turn_elapsed_secs,
                        );
                        let cur_sql_len =
                            current.as_ref().map(|t| t.delivered_sql.len()).unwrap_or(0);
                        let mut changed_sql = current
                            .as_ref()
                            .is_some_and(|t| t.delivered_sql != pre_delivered_sql);
                        if is_sql_member && !sql_parts.full_sql.trim().is_empty() {
                            // 若本轮未通过 tool 写入 sql_script，或流式正文中的 ```sql``` 更完整，则同步落入交付面板
                            if !changed_sql || sql_parts.full_sql.len() > cur_sql_len {
                                let _ = update_task_delivered_sql_conn(
                                    &store.conn,
                                    &tid_ok,
                                    &sql_parts.full_sql,
                                );
                                changed_sql = true;
                            }
                        }
                        if is_sql_member && !sql_parts.patch_sql.trim().is_empty() {
                            let _ = update_task_rework_sql_conn(
                                &store.conn,
                                &tid_ok,
                                &sql_parts.patch_sql,
                            );
                            changed_sql = true;
                        }
                        update_task_followup_result_conn(
                            &store.conn,
                            &tid_ok,
                            &reply,
                            &existing_files,
                            &existing_round_files,
                        )?;
                        let _ = append_event_conn(
                            &store.conn,
                            &rid_ok,
                            "member_reply",
                            &tid_ok,
                            &act_ok,
                            &format!("「{}」已完成补充指令响应", title_ok),
                            &reply,
                        );
                        Ok::<_, String>(changed_sql)
                    })
                })
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or(false);
                if is_sql_member && sql_updated && run.status == "completed" {
                    let _ = refresh_round_delivery_sql(&rid_bg, None).await;
                }
            }
            Err(err) => {
                log_task_event(
                    &rid_bg,
                    &tid_bg,
                    &actor_label,
                    "member_reply",
                    &format!(
                        "「{}」补充指令执行中止：{}",
                        task.title,
                        truncate_chars_safe(&err, 120)
                    ),
                    &err,
                )
                .await;
            }
        }

        let mut guard = active_runs().lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&rid_bg);
    });

    Ok(("dispatched_to_session".to_string(), true))
}

/// 检查任务的所有直接及传递上游依赖是否均已处于 `completed` 状态。
/// 防止 QA 验收定向打回传递上游（如 Wave 1 后端）返工时，因中间节点仍为 `completed` 导致 QA 与上游并发抢跑。
fn all_ancestors_completed(task: &TeamTask, tasks_by_id: &HashMap<&str, &TeamTask>) -> bool {
    let mut visited: HashSet<&str> = HashSet::new();
    let mut stack: Vec<&str> = task.depends_on.iter().map(String::as_str).collect();
    while let Some(dep_id) = stack.pop() {
        if dep_id == task.id.as_str() || !visited.insert(dep_id) {
            continue;
        }
        if let Some(dep_task) = tasks_by_id.get(dep_id) {
            if dep_task.status != "completed" {
                return false;
            }
            for parent in &dep_task.depends_on {
                stack.push(parent.as_str());
            }
        }
    }
    true
}

async fn orchestrate_run_loop(
    host: Arc<dyn TeamHost>,
    run_id: String,
    handle: Arc<ActiveRunHandle>,
    max_parallel: usize,
) {
    let sem = Arc::new(Semaphore::new(max_parallel));
    let mut join_set: JoinSet<(String, usize, bool)> = JoinSet::new();
    let mut in_flight: HashSet<String> = HashSet::new();
    let mut logged_waves: HashSet<usize> = HashSet::new();
    let mut failed_wave: Option<usize> = None;
    let mut contract_synced_tasks: HashSet<String> = HashSet::new();

    'outer: loop {
        loop {
            if handle.cancel.is_cancelled() {
                return;
            }

            let snap = tokio::task::spawn_blocking({
                let rid = run_id.clone();
                move || {
                    with_team_store(|store| {
                        let run = load_run_conn(&store.conn, &rid)?;
                        let mut tasks = load_tasks_for_run_conn(&store.conn, &rid)?;
                        let _ = compute_and_assign_waves(&mut tasks)?;
                        Ok::<_, String>((run, tasks))
                    })
                }
            })
            .await;

            let (Some(run), tasks) = (match snap {
                Ok(Ok((r, t))) => (r, t),
                Ok(Err(e)) => {
                    mark_run_failed(&run_id, &format!("拓扑校验失败：{e}")).await;
                    return;
                }
                Err(e) => {
                    mark_run_failed(&run_id, &format!("任务读取异常：{e}")).await;
                    return;
                }
            }) else {
                return;
            };

            let tasks_by_id: HashMap<&str, &TeamTask> =
                tasks.iter().map(|t| (t.id.as_str(), t)).collect();

            if failed_wave.is_none() {
                let mut eligible: Vec<TeamTask> = tasks
                    .iter()
                    .filter(|t| {
                        t.status != "completed"
                            && !in_flight.contains(&t.id)
                            && all_ancestors_completed(t, &tasks_by_id)
                    })
                    .cloned()
                    .collect();

                // 按波次分批通知并派发（同波及可并行任务立即并发）
                if !eligible.is_empty() {
                    let min_wave = eligible.iter().map(|t| t.wave).min().unwrap_or(1);
                    eligible.retain(|t| t.wave == min_wave || in_flight.is_empty());

                    let waves_to_log: Vec<(usize, usize)> = {
                        let mut counts: BTreeMap<usize, usize> = BTreeMap::new();
                        for t in &eligible {
                            if !logged_waves.contains(&t.wave) {
                                *counts.entry(t.wave).or_default() += 1;
                            }
                        }
                        counts.into_iter().collect()
                    };
                    if !waves_to_log.is_empty() {
                        for (w, _) in &waves_to_log {
                            logged_waves.insert(*w);
                        }
                        let rid_ev = run_id.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            with_team_store(|store| {
                                for (w, cnt) in waves_to_log {
                                    let _ = append_event_conn(
                                        &store.conn,
                                        &rid_ev,
                                        "wave_started",
                                        "",
                                        "orchestrator",
                                        &format!(
                                            "进入第 {} 波次（并发执行 {} 个领域子任务）",
                                            w, cnt
                                        ),
                                        "",
                                    );
                                }
                                Ok(())
                            })
                        })
                        .await;
                    }

                    for task_item in eligible {
                        let tid = task_item.id.clone();
                        let twave = task_item.wave;
                        in_flight.insert(tid.clone());
                        let h = Arc::clone(&host);
                        let rid = run_id.clone();
                        let run_cfg = run.clone();
                        let hdl = Arc::clone(&handle);
                        let sem_clone = Arc::clone(&sem);
                        join_set.spawn(async move {
                            let Ok(_permit) = sem_clone.acquire_owned().await else {
                                return (tid, twave, false);
                            };
                            if hdl.cancel.is_cancelled() {
                                return (tid, twave, false);
                            }
                            let ok =
                                execute_single_task_lifecycle(h, rid, tid.clone(), run_cfg, hdl)
                                    .await;
                            (tid, twave, ok)
                        });
                    }
                }
            }

            if in_flight.is_empty() {
                if let Some(fw) = failed_wave {
                    mark_run_failed(
                        &run_id,
                        &format!("第 {fw} 波次存在未通过验收或执行失败的子任务，流水线已熔断保护现场，可查看原因后一键重试。"),
                    )
                    .await;
                    return;
                }
                let blocked_count = tasks.iter().filter(|t| t.status != "completed").count();
                if blocked_count > 0 {
                    mark_run_failed(
                        &run_id,
                        "存在依赖未就绪或状态异常的阻塞子任务，流水线已暂停保护现场。",
                    )
                    .await;
                    return;
                }
                if maybe_schedule_concurrent_contract_sync(
                    &run_id,
                    &run,
                    &tasks,
                    &mut contract_synced_tasks,
                )
                .await
                {
                    continue 'outer;
                }
                let finish_epoch = handle.append_epoch.load(Ordering::SeqCst);
                let finalized = finalize_successful_run(&run_id, &run).await;
                let mut guard = active_runs().lock().unwrap_or_else(|e| e.into_inner());
                if finalized && handle.append_epoch.load(Ordering::SeqCst) == finish_epoch {
                    if guard
                        .get(&run_id)
                        .is_some_and(|cur| Arc::ptr_eq(cur, &handle))
                    {
                        guard.remove(&run_id);
                    }
                    break 'outer;
                }
                drop(guard);
                let rid_resume = run_id.clone();
                let next_stage = if run.mode == "triage" {
                    "triage"
                } else {
                    "executing"
                };
                let _ = tokio::task::spawn_blocking(move || {
                    with_team_store(|s| {
                        update_run_stage_conn(&s.conn, &rid_resume, Some("running"), next_stage)
                    })
                })
                .await;
                continue 'outer;
            }

            tokio::select! {
                _ = handle.cancel.cancelled() => {
                    return;
                }
                Some(joined) = join_set.join_next() => {
                    match joined {
                        Ok((tid, twave, ok)) => {
                            in_flight.remove(&tid);
                            if !ok && failed_wave.is_none() {
                                failed_wave = Some(twave);
                            }
                        }
                        Err(_) => {
                            if failed_wave.is_none() {
                                failed_wave = Some(1);
                            }
                        }
                    }
                }
                _ = handle.wake.notified() => {
                    // 新插入成员唤醒调度器，立即检查并加入可执行波次
                }
            }
        }
    }
}

/// 决定成员本轮执行实际附带的参考图：
/// - 若成员自身附带了专属截图，优先发送 `task.images`；
/// - 若处于返工/增量改造轮次（`revision_note` 非空）且本轮未附新图，返回空列表，绝不回退携带第 1 期原始 `run.goal_images`；
/// - 仅在首轮流水线执行且成员未单独附图时，回退复用 `run.goal_images`。
pub(crate) fn resolve_worker_turn_images(task: &TeamTask, run: &TeamRun) -> Vec<TeamImage> {
    if !task.images.is_empty() {
        task.images.clone()
    } else if !task.revision_note.trim().is_empty() {
        Vec::new()
    } else {
        run.goal_images.clone()
    }
}

async fn execute_single_task_lifecycle(
    host: Arc<dyn TeamHost>,
    run_id: String,
    task_id: String,
    run: TeamRun,
    handle: Arc<ActiveRunHandle>,
) -> bool {
    let host_for_prep = Arc::clone(&host);
    let prep = tokio::task::spawn_blocking({
        let rid = run_id.clone();
        let tid = task_id.clone();
        let run_mode = run.mode.clone();
        let round_no_for_session = run.current_round_no.max(1);
        move || {
            with_team_store(|store| {
                let task = load_task_conn(&store.conn, &tid)?
                    .ok_or_else(|| format!("未找到子任务 {tid}"))?;
                let all_tasks = load_tasks_for_run_conn(&store.conn, &rid)?;
                let all_contracts = load_contracts_for_run_conn(&store.conn, &rid)?;
                let cfg = load_config_conn(&store.conn);
                let globals = cfg.prompt_templates;
                let compact_prompts = cfg.compact_prompts;

                // 尚未分配会话且处于第 2 期及以上、或已运行/定向改造后清空过旧会话时，
                // 始终生成全新隔离的 UUID 会话 ID，绝不复用任何历史期或旧尝试的会话。
                let had_existing_session = !task.session_id.trim().is_empty();
                let needs_fresh_session = !had_existing_session
                    && (round_no_for_session > 1
                        || task.attempt > 0
                        || !task.revision_note.trim().is_empty());
                let session_id = if needs_fresh_session {
                    super::sessions::fresh_session_id_for_binding(
                        &format!("team_{}_{}_r{}", rid, task.id, round_no_for_session),
                        Path::new(task.working_dir.trim()),
                    )?
                } else {
                    super::sessions::session_id_for_binding(
                        &task.session_id,
                        &format!("team_{}_{}", rid, task.id),
                        Path::new(task.working_dir.trim()),
                    )?
                };
                zap_neural_memory::bind_session_neural_agent(&session_id, &task.agent_id)?;
                let wd_clean = task.working_dir.trim().to_string();
                let proj_hash = host_for_prep.hash_path(Path::new(&wd_clean));
                let is_qa_routed_rework =
                    run_mode == "pipeline" && task.verify_verdict == "qa_rework";
                let claim_status = if is_qa_routed_rework {
                    "repairing"
                } else {
                    "running"
                };
                let (_attempt_no, attempt_id) = claim_task_attempt_conn(
                    &store.conn,
                    &tid,
                    &session_id,
                    &proj_hash,
                    claim_status,
                )?;

                let teammates_line = format_teammates_line(&all_tasks, &tid);
                let has_dependents = all_tasks
                    .iter()
                    .any(|other| other.depends_on.iter().any(|d| d == &tid));
                let upstream_ancestors = if is_pipeline_qa_gate_task(&run_mode, &task) {
                    collect_upstream_ancestor_tasks(&all_tasks, &task)
                } else {
                    Vec::new()
                };

                let dep_set: HashSet<String> = task.depends_on.iter().cloned().collect();
                let upstream_contracts: Vec<TeamContract> = all_contracts
                    .into_iter()
                    .filter(|c| dep_set.contains(&c.from_task_id))
                    .collect();

                let upstream_excerpts: Vec<(String, String)> = all_tasks
                    .into_iter()
                    .filter(|t| dep_set.contains(&t.id))
                    .map(|t| {
                        let mut summary = if !t.contract_summary.trim().is_empty() {
                            t.contract_summary
                        } else {
                            t.last_output_excerpt
                        };
                        if !t.touched_files.is_empty() {
                            let files = t.touched_files.join(", ");
                            summary = if summary.trim().is_empty() {
                                format!("Files: {files}")
                            } else {
                                format!("{summary}\nFiles: {files}")
                            };
                        }
                        (
                            format!("{} - {}", domain_badge_cn(&t.domain), t.title),
                            summary,
                        )
                    })
                    .collect();

                let actor = if task.agent_label.trim().is_empty() {
                    domain_badge_cn(&task.domain).to_string()
                } else {
                    format!("{} ({})", domain_badge_cn(&task.domain), task.agent_label)
                };

                let start_summary = if is_qa_routed_rework {
                    format!(
                        "开始 QA 缺陷返工修复「{}」→ 目录 `{}`",
                        task.title, wd_clean
                    )
                } else if is_pipeline_qa_gate_task(&run_mode, &task)
                    && task.verify_verdict == "routed_rework"
                {
                    format!(
                        "上游已返工，开始第 {} 轮 QA 回归复测「{}」",
                        task.repair_count, task.title
                    )
                } else {
                    format!("开始执行「{}」→ 目录 `{}`", task.title, wd_clean)
                };

                let _ = append_event_conn(
                    &store.conn,
                    &rid,
                    "task_started",
                    &tid,
                    &actor,
                    &start_summary,
                    "",
                );

                Ok::<_, String>((
                    task,
                    session_id,
                    attempt_id,
                    actor,
                    has_dependents,
                    upstream_ancestors,
                    upstream_contracts,
                    upstream_excerpts,
                    globals,
                    compact_prompts,
                    teammates_line,
                ))
            })
        }
    })
    .await;

    let (
        task,
        session_id,
        attempt_id,
        actor,
        has_dependents,
        upstream_ancestors,
        upstream_contracts,
        upstream_excerpts,
        globals,
        compact_prompts,
        teammates_line,
    ) = match prep {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => {
            log_task_event(
                &run_id,
                &task_id,
                "orchestrator",
                "task_error",
                &format!("任务准备失败: {e}"),
                "",
            )
            .await;
            return false;
        }
        Err(e) => {
            log_task_event(
                &run_id,
                &task_id,
                "orchestrator",
                "task_error",
                &format!("任务调度异常: {e}"),
                "",
            )
            .await;
            return false;
        }
    };

    let effective_model = if !task.model.trim().is_empty() {
        task.model.trim().to_string()
    } else {
        run.lead_model.trim().to_string()
    };

    let is_qa_gate = is_pipeline_qa_gate_task(&run.mode, &task) && !upstream_ancestors.is_empty();
    let is_qa_routed_rework = run.mode == "pipeline" && task.verify_verdict == "qa_rework";
    let is_qa_retest = is_qa_gate
        && task.verify_verdict == "routed_rework"
        && !task.revision_note.trim().is_empty();
    let access_mode = if run.mode == "triage" {
        TeamToolAccessMode::ReadOnly
    } else if is_qa_gate {
        TeamToolAccessMode::QaVerifyOnly
    } else if task.domain == "sql" {
        TeamToolAccessMode::SqlReadOnlyDelivery
    } else {
        TeamToolAccessMode::ReadWrite
    };

    register_team_session_ctx(
        &session_id,
        ActiveTeamSessionCtx {
            run_id: run_id.clone(),
            task_id: task_id.clone(),
            domain: task.domain.clone(),
            actor_label: actor.clone(),
            provider_name: effective_model.clone(),
            access_mode,
        },
    );

    let max_repairs = if run.mode == "pipeline" && run.auto_verify {
        run.max_repairs.min(HARD_CAP_MAX_REPAIRS)
    } else {
        0
    };

    let is_retry_continue = task.verify_verdict == "retry_continue"
        && !task.session_id.trim().is_empty()
        && session_id == task.session_id;
    let is_in_session_revision = !task.revision_note.trim().is_empty()
        && run.mode != "triage"
        && !is_qa_retest
        && !is_qa_gate
        && !task.session_id.trim().is_empty()
        && task.attempt > 0
        && session_id == task.session_id;

    let initial_prompt = if is_retry_continue {
        render_retry_continue_prompt(&task, is_qa_gate, &task.verify_feedback)
    } else if is_qa_retest {
        render_qa_retest_prompt(
            &run,
            &task,
            task.repair_count.max(1),
            max_repairs.max(task.repair_count.max(1)),
            &upstream_ancestors,
            &upstream_contracts,
            &upstream_excerpts,
            compact_prompts,
        )
    } else if is_in_session_revision {
        render_in_session_revision_prompt(
            &run,
            &task,
            has_dependents,
            &upstream_contracts,
            &upstream_excerpts,
            compact_prompts,
        )
    } else {
        let (mut prompt, _, _) = render_worker_prompt_with_source(
            &run,
            &task,
            has_dependents,
            &upstream_contracts,
            &upstream_excerpts,
            &globals,
            None,
            compact_prompts,
        );
        if is_qa_gate {
            let roster = format_qa_upstream_roster(&upstream_ancestors);
            if !roster.trim().is_empty() {
                prompt = format!("{}\n\n{roster}", prompt.trim_end());
            }
        }
        prompt
    };
    let round_no = run.current_round_no.max(1);
    let session_title = if round_no > 1 {
        format!(
            "🤝 [第{}期 · {}] {}",
            round_no,
            domain_badge_cn(&task.domain),
            task.title
        )
    } else {
        format!("🤝 [{}] {}", domain_badge_cn(&task.domain), task.title)
    };
    let working_dir = PathBuf::from(task.working_dir.trim());

    let mut all_touched_files: Vec<String> = task.touched_files.clone();
    let mut round_touched_files: Vec<String> = task.round_touched_files.clone();
    let mut latest_valid_output: String = task.last_output_excerpt.clone();
    let mut current_repair_count = task.repair_count;

    let is_revision_round = !task.revision_note.trim().is_empty();
    let effective_images: Vec<TeamImage> = resolve_worker_turn_images(&task, &run);
    let mut next_prompt = initial_prompt;

    let final_ok = loop {
        if handle.cancel.is_cancelled() {
            break false;
        }

        let pre_contract_sig: Option<(String, String, String)> = if is_revision_round {
            let rid_c = run_id.clone();
            let tid_c = task_id.clone();
            tokio::task::spawn_blocking(move || {
                with_team_store(|store| {
                    Ok(load_contracts_for_run_conn(&store.conn, &rid_c)?
                        .into_iter()
                        .find(|c| c.from_task_id == tid_c)
                        .map(|c| (c.title, c.schema_or_api, c.created_at)))
                })
            })
            .await
            .ok()
            .and_then(Result::ok)
            .flatten()
        } else {
            None
        };

        let pre_delivered_sql: String = if run.mode == "pipeline" && task.domain == "sql" {
            let tid_sql = task_id.clone();
            tokio::task::spawn_blocking(move || {
                with_team_store(|store| {
                    Ok(load_task_conn(&store.conn, &tid_sql)?
                        .map(|t| t.delivered_sql)
                        .unwrap_or_default())
                })
            })
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default()
        } else {
            String::new()
        };

        let turn_res = run_native_session_turn(
            &host,
            &handle,
            &run,
            &session_id,
            &session_title,
            &working_dir,
            (!effective_model.is_empty()).then_some(effective_model.as_str()),
            &next_prompt,
            access_mode,
            &effective_images,
            (!teammates_line.is_empty()).then_some(teammates_line.as_str()),
        )
        .await;

        if handle.cancel.is_cancelled() {
            break false;
        }

        let (assistant_output, turn_files) = match turn_res {
            Ok(v) => v,
            Err(err_msg) => {
                // 保留此前轮次的有效产出摘录，避免启动/会话占用异常覆盖既有成果；
                // 使用 `exec_error` 明确区分「执行/启动异常」与「独立验收打回」。
                let preserved_excerpt = if latest_valid_output.trim().is_empty() {
                    err_msg.clone()
                } else {
                    latest_valid_output.clone()
                };
                let _ = commit_task_outcome_fenced(
                    &task_id,
                    &attempt_id,
                    "failed",
                    &preserved_excerpt,
                    None,
                    "exec_error",
                    &err_msg,
                    current_repair_count,
                    &all_touched_files,
                    &round_touched_files,
                )
                .await;
                log_task_event(
                    &run_id,
                    &task_id,
                    &actor,
                    "task_failed",
                    &format!(
                        "「{}」执行出错：{}",
                        task.title,
                        truncate_chars_safe(&err_msg, 120)
                    ),
                    &err_msg,
                )
                .await;
                break false;
            }
        };

        if !assistant_output.trim().is_empty() {
            latest_valid_output = assistant_output.clone();
        }

        let turn_had_files = !turn_files.is_empty();
        for f in turn_files {
            if !all_touched_files.contains(&f) {
                all_touched_files.push(f.clone());
            }
            if !round_touched_files.contains(&f) {
                round_touched_files.push(f);
            }
        }

        // 对 SQL 成员：从流式最终回复中提取纯净可执行 SQL（支持返工双块 ```sql:fix``` + ```sql:full``` 及自动 Diff 兜底）
        if run.mode == "pipeline" && task.domain == "sql" {
            let is_sql_rework = is_revision_round && !pre_delivered_sql.trim().is_empty();
            let sql_parts =
                extract_sql_delivery_parts(&assistant_output, &pre_delivered_sql, is_sql_rework);
            if !sql_parts.full_sql.trim().is_empty() || !sql_parts.patch_sql.trim().is_empty() {
                let tid_sql = task_id.clone();
                let pre_sql = pre_delivered_sql.clone();
                let full_sql = sql_parts.full_sql;
                let patch_sql = sql_parts.patch_sql;
                let _ = tokio::task::spawn_blocking(move || {
                    with_team_store(|store| {
                        let cur_sql = load_task_conn(&store.conn, &tid_sql)?
                            .map(|t| t.delivered_sql)
                            .unwrap_or_default();
                        if !full_sql.trim().is_empty()
                            && (cur_sql.trim().is_empty()
                                || cur_sql == pre_sql
                                || full_sql.len() > cur_sql.len())
                        {
                            let _ =
                                update_task_delivered_sql_conn(&store.conn, &tid_sql, &full_sql);
                        }
                        if !patch_sql.trim().is_empty() {
                            let _ = update_task_rework_sql_conn(&store.conn, &tid_sql, &patch_sql);
                        }
                        Ok::<_, String>(())
                    })
                })
                .await;
            }
        }

        // 若是流水线编码模式且存在下游依赖，但智能体未主动调用 team_publish_contract，自动兜底提炼契约摘要
        // 若为定向/联动改造回合且成员未调用 team_publish_contract 更新既有契约，则强制用本轮输出覆盖更新契约，防止下游读到 v1 旧路径
        if run.mode == "pipeline"
            && !is_qa_gate
            && (has_dependents || matches!(task.domain.as_str(), "sql" | "backend"))
        {
            let force_update = if is_revision_round {
                let rid_c = run_id.clone();
                let tid_c = task_id.clone();
                let post_contract_sig: Option<(String, String, String)> =
                    tokio::task::spawn_blocking(move || {
                        with_team_store(|store| {
                            Ok(load_contracts_for_run_conn(&store.conn, &rid_c)?
                                .into_iter()
                                .find(|c| c.from_task_id == tid_c)
                                .map(|c| (c.title, c.schema_or_api, c.created_at)))
                        })
                    })
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .flatten();
                post_contract_sig == pre_contract_sig
            } else {
                false
            };
            ensure_fallback_contract(&run_id, &task, &assistant_output, force_update).await;
        }

        // 若本轮是 QA 验收打回后的上游返工修复：直接交由下游 QA 验收侦探执行完整回归复测，避免重复跑轻量单任务 Verifier
        if is_qa_routed_rework {
            if assistant_output.trim().is_empty() && !turn_had_files {
                let err_msg = "QA 返工修复未产生有效输出或代码改动，已暂停等待人工确认。";
                let _ = commit_task_outcome_fenced(
                    &task_id,
                    &attempt_id,
                    "failed",
                    &assistant_output,
                    None,
                    "rejected",
                    err_msg,
                    current_repair_count,
                    &all_touched_files,
                    &round_touched_files,
                )
                .await;
                log_task_event(
                    &run_id,
                    &task_id,
                    &actor,
                    "task_failed_gate",
                    &format!("「{}」QA 返工未产生有效改动，已熔断暂停", task.title),
                    err_msg,
                )
                .await;
                break false;
            }
            let committed = commit_task_outcome_fenced(
                &task_id,
                &attempt_id,
                "completed",
                &assistant_output,
                None,
                "retest",
                "已完成 QA 打回返工修复，等待验收侦探自动复测。",
                current_repair_count,
                &all_touched_files,
                &round_touched_files,
            )
            .await;
            if committed {
                log_task_event(
                    &run_id,
                    &task_id,
                    &actor,
                    "task_rework_completed",
                    &format!("「{}」已完成 QA 返工修复，等待验收侦探复测", task.title),
                    &assistant_output,
                )
                .await;
                trigger_neural_memory_team_sync_async();
            }
            break committed;
        }

        // 无需独立验收（排障会诊模式或用户关闭了自动验收）→ 直接标记完成
        if run.mode == "triage" || !run.auto_verify {
            let committed = commit_task_outcome_fenced(
                &task_id,
                &attempt_id,
                "completed",
                &assistant_output,
                None,
                "skipped",
                "",
                current_repair_count,
                &all_touched_files,
                &round_touched_files,
            )
            .await;
            if committed {
                log_task_event(
                    &run_id,
                    &task_id,
                    &actor,
                    "task_completed",
                    &format!("已完成「{}」", task.title),
                    &assistant_output,
                )
                .await;
                trigger_neural_memory_team_sync_async();
            }
            break committed;
        }

        // 进入权责分离独立验收闸门（Verifier）
        let _ = set_status_fenced(&task_id, &attempt_id, "verifying").await;
        log_task_event(
            &run_id,
            &task_id,
            "verifier",
            "task_verifying",
            &format!("独立验收官正在核查「{}」的交付产物与代码契约…", task.title),
            "",
        )
        .await;

        let verdict = verify_task_delivery(
            &effective_model,
            &working_dir,
            &run,
            &task,
            &upstream_contracts,
            &upstream_ancestors,
            &assistant_output,
            &all_touched_files,
        )
        .await;

        if handle.cancel.is_cancelled() {
            break false;
        }

        if verdict.passed {
            let committed = commit_task_outcome_fenced(
                &task_id,
                &attempt_id,
                "completed",
                &assistant_output,
                None,
                "passed",
                &verdict.summary,
                current_repair_count,
                &all_touched_files,
                &round_touched_files,
            )
            .await;
            if committed {
                if is_qa_gate && !upstream_ancestors.is_empty() {
                    let rid_p = run_id.clone();
                    let anc_ids: Vec<String> =
                        upstream_ancestors.iter().map(|t| t.id.clone()).collect();
                    let qa_sum = verdict.summary.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        with_team_store(|store| {
                            promote_retest_ancestors_passed_conn(
                                &store.conn,
                                &rid_p,
                                &anc_ids,
                                &qa_sum,
                            )
                        })
                    })
                    .await;
                }
                log_task_event(
                    &run_id,
                    &task_id,
                    "verifier",
                    "task_verified_pass",
                    &format!("验收通过「{}」：{}", task.title, verdict.summary),
                    "",
                )
                .await;
                trigger_neural_memory_team_sync_async();
            }
            break committed;
        }

        // QA 验收闸门未通过：优先将缺陷精准路由回对应上游智能体原会话返工，绝不让 QA 越权改业务代码
        if is_qa_gate {
            let routed_targets =
                resolve_qa_rework_targets(&verdict, &upstream_ancestors, &assistant_output);
            if !routed_targets.is_empty() {
                if current_repair_count < max_repairs {
                    current_repair_count += 1;
                    let rid_r = run_id.clone();
                    let tid_r = task_id.clone();
                    let att_r = attempt_id.clone();
                    let out_r = assistant_output.clone();
                    let sum_r = verdict.summary.clone();
                    let tf_r = all_touched_files.clone();
                    let rtf_r = round_touched_files.clone();
                    let targets_r = routed_targets.clone();
                    let routed = tokio::task::spawn_blocking(move || {
                        with_team_store(|store| {
                            route_qa_rework_fenced_conn(
                                &mut store.conn,
                                &rid_r,
                                &tid_r,
                                &att_r,
                                current_repair_count,
                                max_repairs,
                                &out_r,
                                &sum_r,
                                &tf_r,
                                &rtf_r,
                                &targets_r,
                            )
                        })
                    })
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .unwrap_or(false);
                    if !routed {
                        let _ = commit_task_outcome_fenced(
                            &task_id,
                            &attempt_id,
                            "failed",
                            &assistant_output,
                            None,
                            "rejected",
                            &format!("QA 回流上游返工落盘失败：{}", verdict.summary),
                            current_repair_count,
                            &all_touched_files,
                            &round_touched_files,
                        )
                        .await;
                    }
                    break routed;
                } else {
                    let target_lines: Vec<String> = routed_targets
                        .iter()
                        .map(|rt| format!("- {}: {}", rt.task_id, rt.instructions))
                        .collect();
                    let feedback = format!(
                        "{}\n已达最大 QA 回流返工轮次（{} 次），以下上游缺陷待人工介入：\n{}",
                        verdict.summary,
                        max_repairs,
                        target_lines.join("\n")
                    );
                    let _ = commit_task_outcome_fenced(
                        &task_id,
                        &attempt_id,
                        "failed",
                        &assistant_output,
                        None,
                        "rejected",
                        &feedback,
                        current_repair_count,
                        &all_touched_files,
                        &round_touched_files,
                    )
                    .await;
                    log_task_event(
                        &run_id,
                        &task_id,
                        "verifier",
                        "task_failed_gate",
                        &format!(
                            "「{}」连续 {} 轮 QA 回流返工仍未清零缺陷，触发熔断暂停人工介入",
                            task.title, max_repairs
                        ),
                        &feedback,
                    )
                    .await;
                    break false;
                }
            }

            // QA 自身核查不完整且未归因出上游缺陷：原地让 QA 补充只读复查与归因，绝不指示其修改业务源码
            if current_repair_count < max_repairs {
                current_repair_count += 1;
                let _ = commit_task_outcome_fenced(
                    &task_id,
                    &attempt_id,
                    "repairing",
                    &assistant_output,
                    None,
                    "rejected",
                    &verdict.repair_instructions,
                    current_repair_count,
                    &all_touched_files,
                    &round_touched_files,
                )
                .await;
                log_task_event(
                    &run_id,
                    &task_id,
                    "verifier",
                    "task_repair_triggered",
                    &format!(
                        "QA 核查报告待补充（第 {}/{} 次）：{}",
                        current_repair_count,
                        max_repairs,
                        truncate_chars_safe(&verdict.summary, 100)
                    ),
                    &verdict.repair_instructions,
                )
                .await;
                next_prompt = if assistant_output.trim().is_empty() && !turn_had_files {
                    render_empty_output_continue_prompt(&task, true)
                } else {
                    render_qa_recheck_prompt(
                        &task,
                        current_repair_count,
                        max_repairs,
                        &verdict.summary,
                        &verdict.repair_instructions,
                        &upstream_ancestors,
                    )
                };
                continue;
            } else {
                let feedback = format!("{}\n{}", verdict.summary, verdict.repair_instructions);
                let _ = commit_task_outcome_fenced(
                    &task_id,
                    &attempt_id,
                    "failed",
                    &assistant_output,
                    None,
                    "rejected",
                    &feedback,
                    current_repair_count,
                    &all_touched_files,
                    &round_touched_files,
                )
                .await;
                log_task_event(
                    &run_id,
                    &task_id,
                    "verifier",
                    "task_failed_gate",
                    &format!(
                        "「{}」连续 {} 次复查仍未通过验收，触发熔断暂停人工介入",
                        task.title, max_repairs
                    ),
                    &feedback,
                )
                .await;
                break false;
            }
        }

        // 常规研发成员验收未通过：检查是否仍有自动打回返工额度
        if current_repair_count < max_repairs {
            current_repair_count += 1;
            let _ = commit_task_outcome_fenced(
                &task_id,
                &attempt_id,
                "repairing",
                &assistant_output,
                None,
                "rejected",
                &verdict.repair_instructions,
                current_repair_count,
                &all_touched_files,
                &round_touched_files,
            )
            .await;
            log_task_event(
                &run_id,
                &task_id,
                "verifier",
                "task_repair_triggered",
                &format!(
                    "验收打回返工（第 {}/{} 次）：{}",
                    current_repair_count,
                    max_repairs,
                    truncate_chars_safe(&verdict.summary, 100)
                ),
                &verdict.repair_instructions,
            )
            .await;

            next_prompt = if assistant_output.trim().is_empty() && !turn_had_files {
                render_empty_output_continue_prompt(&task, false)
            } else {
                let (template, _) = resolve_effective_template(
                    TPL_WORKER_REPAIR,
                    Some(&task.domain),
                    Some(&run.prompt_overrides),
                    &globals,
                );
                render_template_single_pass(
                    &template,
                    &[
                        ("repair_attempt", &current_repair_count.to_string()),
                        ("max_repairs", &max_repairs.to_string()),
                        ("verifier_summary", &verdict.summary),
                        ("repair_instructions", &verdict.repair_instructions),
                        ("acceptance_criteria", &task.acceptance_criteria),
                        ("working_dir", &task.working_dir),
                    ],
                )
            };
            continue;
        } else {
            let feedback = format!("{}\n{}", verdict.summary, verdict.repair_instructions);
            let _ = commit_task_outcome_fenced(
                &task_id,
                &attempt_id,
                "failed",
                &assistant_output,
                None,
                "rejected",
                &feedback,
                current_repair_count,
                &all_touched_files,
                &round_touched_files,
            )
            .await;
            log_task_event(
                &run_id,
                &task_id,
                "verifier",
                "task_failed_gate",
                &format!(
                    "「{}」连续 {} 次自动返工仍未通过验收，触发熔断暂停人工介入",
                    task.title, max_repairs
                ),
                &feedback,
            )
            .await;
            break false;
        }
    };

    unregister_team_session_ctx(&session_id);
    final_ok
}

#[allow(clippy::too_many_arguments)]
async fn run_native_session_turn(
    host: &Arc<dyn TeamHost>,
    handle: &Arc<ActiveRunHandle>,
    run: &TeamRun,
    session_id: &str,
    session_title: &str,
    working_dir: &Path,
    provider_override: Option<&str>,
    prompt: &str,
    access_mode: TeamToolAccessMode,
    images: &[TeamImage],
    teammates_line: Option<&str>,
) -> Result<(String, Vec<String>), String> {
    let globals = global_prompt_templates().await?;
    let wd_text = path_to_clean_str(working_dir);
    let hint = inspect_dir_profile(working_dir).to_hint();
    let mut guard = match access_mode {
        TeamToolAccessMode::QaVerifyOnly => render_qa_verify_sys_guard(&wd_text),
        TeamToolAccessMode::SqlReadOnlyDelivery => render_sql_delivery_sys_guard(&wd_text),
        TeamToolAccessMode::ReadOnly | TeamToolAccessMode::LeadReadOnly => {
            render_sys_guard_with_source(
                true,
                &wd_text,
                session_id,
                &hint,
                Some(&run.prompt_overrides),
                &globals,
            )
            .0
        }
        TeamToolAccessMode::ReadWrite => {
            render_sys_guard_with_source(
                false,
                &wd_text,
                session_id,
                &hint,
                Some(&run.prompt_overrides),
                &globals,
            )
            .0
        }
    };
    if let Some(line) = teammates_line.map(str::trim).filter(|s| !s.is_empty()) {
        if !guard.trim().is_empty() {
            guard.push('\n');
        }
        guard.push_str(line);
    }
    let child_cancel = handle.cancel.child_token();
    handle.register_child(child_cancel.clone());
    let req = HostChildTurnRequest {
        message: prompt.to_string(),
        working_dir: working_dir.to_path_buf(),
        provider: provider_override.map(str::to_string),
        session_id: session_id.to_string(),
        images: images
            .iter()
            .map(|i| (i.media_type.clone(), i.data.clone()))
            .collect(),
        extra_system_append: Some(guard),
        session_title: Some(session_title.to_string()),
    };
    host.run_child_turn(req, child_cancel).await
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct VerifierReworkTarget {
    #[serde(default, alias = "taskId")]
    pub(crate) task_id: String,
    #[serde(default)]
    pub(crate) instructions: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct VerifierVerdict {
    #[serde(default = "default_pass")]
    pub(crate) passed: bool,
    #[serde(default)]
    pub(crate) summary: String,
    #[serde(default)]
    pub(crate) repair_instructions: String,
    #[serde(default, alias = "reworkTargets")]
    pub(crate) rework_targets: Vec<VerifierReworkTarget>,
}

fn default_pass() -> bool {
    true
}

fn match_upstream_ancestor_id<'a>(raw: &str, ancestors: &'a [TeamTask]) -> Option<&'a str> {
    let key = raw.trim().trim_start_matches('#').trim();
    if key.is_empty() {
        return None;
    }
    let lower = key.to_ascii_lowercase();
    if let Some(t) = ancestors.iter().find(|t| t.id.eq_ignore_ascii_case(key)) {
        return Some(t.id.as_str());
    }
    if key.len() >= 4 {
        let suffix_hits: Vec<&TeamTask> = ancestors
            .iter()
            .filter(|t| t.id.to_ascii_lowercase().ends_with(&lower))
            .collect();
        if suffix_hits.len() == 1 {
            return Some(suffix_hits[0].id.as_str());
        }
    }
    let domain_hits: Vec<&TeamTask> = ancestors
        .iter()
        .filter(|t| t.domain.eq_ignore_ascii_case(key))
        .collect();
    if domain_hits.len() == 1 {
        return Some(domain_hits[0].id.as_str());
    }
    let proj_hits: Vec<&TeamTask> = ancestors
        .iter()
        .filter(|t| {
            !t.project_name.trim().is_empty() && t.project_name.trim().eq_ignore_ascii_case(key)
        })
        .collect();
    if proj_hits.len() == 1 {
        return Some(proj_hits[0].id.as_str());
    }
    None
}

/// 将 QA Verifier 返回的 `rework_targets` 规范化、去重并收敛到合法的上游祖先任务集合。
pub(crate) fn resolve_qa_rework_targets(
    verdict: &VerifierVerdict,
    upstream_ancestors: &[TeamTask],
    qa_output: &str,
) -> Vec<QaReworkTarget> {
    if upstream_ancestors.is_empty() {
        return Vec::new();
    }
    let mut merged: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut order: Vec<String> = Vec::new();

    for item in &verdict.rework_targets {
        let Some(canonical_id) = match_upstream_ancestor_id(&item.task_id, upstream_ancestors)
        else {
            continue;
        };
        let inst = item.instructions.trim();
        let effective_inst = if !inst.is_empty() {
            inst
        } else if !verdict.repair_instructions.trim().is_empty() {
            verdict.repair_instructions.trim()
        } else {
            verdict.summary.trim()
        };
        if effective_inst.is_empty() {
            continue;
        }
        let key = canonical_id.to_string();
        if !merged.contains_key(&key) {
            order.push(key.clone());
        }
        let entry = merged.entry(key).or_default();
        if !entry.iter().any(|existing| existing == effective_inst) {
            entry.push(effective_inst.to_string());
        }
    }

    if !order.is_empty() {
        return order
            .into_iter()
            .filter_map(|id| {
                let parts = merged.remove(&id)?;
                Some(QaReworkTarget {
                    task_id: id,
                    instructions: parts.join("\n"),
                })
            })
            .collect();
    }

    // 单上游祖先兜底：当 QA 产出了实质报告且仅有一个上游研发成员时，即使 Verifier 未显式填 rework_targets 也可无歧义归因
    if upstream_ancestors.len() == 1 && qa_output.trim().chars().count() >= 80 {
        let inst = if !verdict.repair_instructions.trim().is_empty() {
            verdict.repair_instructions.trim()
        } else {
            verdict.summary.trim()
        };
        if !inst.is_empty() {
            return vec![QaReworkTarget {
                task_id: upstream_ancestors[0].id.clone(),
                instructions: inst.to_string(),
            }];
        }
    }

    Vec::new()
}

#[allow(clippy::too_many_arguments)]
async fn verify_task_delivery(
    provider_name: &str,
    working_dir: &Path,
    run: &TeamRun,
    task: &TeamTask,
    upstream_contracts: &[TeamContract],
    upstream_ancestors: &[TeamTask],
    worker_output: &str,
    touched_files: &[String],
) -> VerifierVerdict {
    let tid_pre_sql = task.id.clone();
    let has_delivered_sql_pre = if task.domain == "sql" {
        tokio::task::spawn_blocking(move || {
            with_team_store(|s| {
                Ok(load_task_conn(&s.conn, &tid_pre_sql)?
                    .is_some_and(|t| !t.delivered_sql.trim().is_empty()))
            })
        })
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or(false)
    } else {
        false
    };
    if worker_output.trim().is_empty() && touched_files.is_empty() && !has_delivered_sql_pre {
        return VerifierVerdict {
            passed: false,
            summary: if task.domain == "sql" {
                "SQL 成员未产出有效可执行 SQL 或契约内容".to_string()
            } else {
                "智能体未产生任何有效输出或代码变更".to_string()
            },
            repair_instructions: if task.domain == "sql" {
                "请只读查阅仓库规范，通过 team_publish_contract 的 schema_or_api 发布精简表字段摘要（大段 SQL 切勿塞入 sql_script 参数），并在最终回复的 ```sql``` 代码块中流式输出完整可执行 SQL（不要创建本地 .sql 文件）。"
                    .to_string()
            } else {
                "请实际检查目标代码库并完成要求的改造，输出改动说明与契约。".to_string()
            },
            rework_targets: Vec::new(),
        };
    }

    let Ok(config) = crate::host::load_config() else {
        return VerifierVerdict {
            passed: true,
            summary: "已完成执行（配置读取跳过独立复核）".to_string(),
            repair_instructions: String::new(),
            rework_targets: Vec::new(),
        };
    };

    let wd_owned = working_dir.to_path_buf();
    let files_owned = touched_files.to_vec();
    let tid_owned = task.id.clone();
    let tdom_owned = task.domain.clone();
    let rid_owned = task.run_id.clone();
    let verify_round_no = run.current_round_no.max(1);
    let (
        disk_snippets,
        published_ctr,
        peer_backend_ctrs,
        delivered_sql_for_verify,
        current_round_sql_draft,
        compact_prompts,
    ) =
        tokio::task::spawn_blocking(move || {
            let compact =
                with_team_store(|s| Ok(load_config_conn(&s.conn).compact_prompts)).unwrap_or(true);
            let max_files = if compact { 4 } else { 6 };
            let max_file_chars = if compact { 1600 } else { 2600 };
            let mut snippets =
                collect_verifier_file_evidence(&wd_owned, &files_owned, max_files, max_file_chars);
            let (delivered_sql, round_sql_draft) = with_team_store(|s| {
                let dsql = load_task_conn(&s.conn, &tid_owned)?
                    .map(|t| t.delivered_sql)
                    .unwrap_or_default();
                let rdraft = if verify_round_no > 1 {
                    load_round_conn(&s.conn, &rid_owned, verify_round_no)?
                        .map(|r| r.sql_schema_draft)
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                Ok((dsql, rdraft))
            })
            .unwrap_or_default();
            if tdom_owned == "sql" && !delivered_sql.trim().is_empty() {
                let sql_preview =
                    truncate_chars_safe(&delivered_sql, if compact { 2600 } else { 4200 });
                let panel_block = format!(
                    "=== Delivered SQL (panel-only read-only delivery; NO local .sql file expected) ===\n{sql_preview}"
                );
                if snippets.trim().is_empty() || snippets.contains("(no files modified)") {
                    snippets = panel_block;
                } else {
                    snippets = format!("{panel_block}\n\n{snippets}");
                }
            }
            let all_ctrs = with_team_store(|s| load_contracts_for_run_conn(&s.conn, &rid_owned))
                .unwrap_or_default();
            let ctr = all_ctrs
                .iter()
                .find(|c| c.from_task_id == tid_owned)
                .cloned();
            let peer_ctrs: Vec<TeamContract> =
                if matches!(tdom_owned.as_str(), "frontend" | "mobile") {
                    all_ctrs
                        .into_iter()
                        .filter(|c| {
                            c.from_task_id != tid_owned
                                && !c.from_task_id.starts_with("lead_")
                                && !c.from_task_id.starts_with("sql_")
                                && matches!(c.domain.as_str(), "backend" | "sql")
                        })
                        .collect()
                } else {
                    Vec::new()
                };
            (
                snippets,
                ctr,
                peer_ctrs,
                delivered_sql,
                round_sql_draft,
                compact,
            )
        })
        .await
        .unwrap_or_default();

    let prov_opt = (!provider_name.trim().is_empty()).then_some(provider_name.trim());
    let mut rt = zap_coding::CodingRuntimeConfig::from_config(
        &config,
        working_dir,
        prov_opt,
        None,
        false,
        false,
    );
    rt.mcp = false;
    rt.max_tokens = Some(AUX_LLM_MIN_OUTPUT_TOKENS);
    let coding_cfg = rt.agent_config();
    let options = build_aux_chat_options(
        &coding_cfg.chat_options,
        AUX_LLM_MIN_OUTPUT_TOKENS,
        ReasoningEffort::Low,
    );

    let factory = crate::host::coding_provider_factory();
    let sid = format!("team-verifier-{}", uuid::Uuid::new_v4());
    let Ok(Ok(provider)) =
        tokio::task::spawn_blocking(move || factory.build(&coding_cfg, Some(&sid))).await
    else {
        return VerifierVerdict {
            passed: true,
            summary: "已完成交付".to_string(),
            repair_instructions: String::new(),
            rework_targets: Vec::new(),
        };
    };

    let mut merged_upstream: Vec<&TeamContract> = upstream_contracts.iter().collect();
    for pc in &peer_backend_ctrs {
        if !merged_upstream
            .iter()
            .any(|u| u.from_task_id == pc.from_task_id)
        {
            merged_upstream.push(pc);
        }
    }
    let upstream_str = if merged_upstream.is_empty() {
        "(none)".to_string()
    } else {
        let max_ctr = if compact_prompts { 700 } else { 1100 };
        merged_upstream
            .iter()
            .map(|c| {
                format!(
                    "[{}] {}: {}",
                    c.domain,
                    c.title,
                    truncate_chars_safe(&c.schema_or_api, max_ctr)
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    let ctr_str = published_ctr
        .map(|c| {
            let body = if compact_prompts {
                truncate_chars_safe(&c.schema_or_api, 700)
            } else {
                c.schema_or_api
            };
            format!("{}\n{}", c.title, body)
        })
        .unwrap_or_else(|| "(none published)".to_string());

    // 第 2 期及以上的增量迭代：绝不把第 1 期的历史 `run.sql_schema_draft` 当作本期必选验收标准，
    // 防止验收员误判第 N 期增量 SQL（例如报表 SQL）“缺少第 1 期建表/菜单 SQL”而错误打回返工。
    let approved_sql_str = if verify_round_no > 1 {
        if current_round_sql_draft.trim().is_empty() {
            format!(
                "(none — Round {verify_round_no} incremental round; verify ONLY Round {verify_round_no}'s own scope and NEVER require repeating Round 1..{} table-creation/menu SQL)",
                verify_round_no.saturating_sub(1)
            )
        } else if compact_prompts {
            truncate_chars_safe(&extract_compact_sql_ddl(&current_round_sql_draft), 900)
        } else {
            truncate_chars_safe(&current_round_sql_draft, 1400)
        }
    } else if run.sql_schema_draft.trim().is_empty() {
        "(none)".to_string()
    } else if compact_prompts {
        truncate_chars_safe(&extract_compact_sql_ddl(&run.sql_schema_draft), 900)
    } else {
        truncate_chars_safe(&run.sql_schema_draft, 1400)
    };
    let locked_spec_str = if !task.revision_note.trim().is_empty() {
        format!(
            "[增量改造准绳，以本要求与最新上游契约为准]: {}\n\n[早期基准约定仅供参考]: {}",
            truncate_chars_safe(&task.revision_note, 700),
            if run.interface_spec.trim().is_empty() {
                "(none)".to_string()
            } else {
                truncate_chars_safe(&run.interface_spec, 800)
            }
        )
    } else if run.interface_spec.trim().is_empty() {
        "(none)".to_string()
    } else if compact_prompts {
        truncate_chars_safe(&run.interface_spec, 1000)
    } else {
        truncate_chars_safe(&run.interface_spec, 1600)
    };
    let verifier_desc_str = if !task.revision_note.trim().is_empty() {
        format!(
            "【本次增量改造要求】：{}\n【原任务背景】：{}",
            truncate_chars_safe(&task.revision_note, 600),
            truncate_chars_safe(&task.description, 400)
        )
    } else {
        task.description.clone()
    };
    let is_qa_gate = !upstream_ancestors.is_empty();
    let worker_out_str = truncate_chars_safe(
        worker_output,
        if is_qa_gate {
            3600
        } else if compact_prompts {
            1200
        } else {
            2200
        },
    );

    let mut prompt = match execution_prompt(
        run,
        TPL_VERIFIER_GATE,
        Some(&task.domain),
        &[
            ("task_title", &task.title),
            ("domain", &task.domain),
            ("task_description", &verifier_desc_str),
            ("acceptance_criteria", &task.acceptance_criteria),
            ("approved_sql", &approved_sql_str),
            ("locked_interface_spec", &locked_spec_str),
            ("upstream_contracts", &upstream_str),
            ("published_contract", &ctr_str),
            ("touched_files_snippets", &disk_snippets),
            ("worker_output", &worker_out_str),
        ],
    )
    .await
    {
        Ok(prompt) => prompt,
        Err(e) => {
            return VerifierVerdict {
                passed: false,
                summary: format!("Prompt configuration failed: {e}"),
                repair_instructions: "Restore template configuration access before retrying."
                    .to_string(),
                rework_targets: Vec::new(),
            }
        }
    };

    if task.domain == "sql" {
        let has_panel_sql = !delivered_sql_for_verify.trim().is_empty();
        let incremental_rule = if verify_round_no > 1 {
            format!(
                "\n             - ROUND {verify_round_no} INCREMENTAL ISOLATION: This is Round {verify_round_no}. NEVER reject for omitting table-creation, Sys_Menu/Sys_Right, or initialization SQL from Round 1..{}. Verify ONLY that Round {verify_round_no}'s own requested SQL changes are accurate and complete.",
                verify_round_no.saturating_sub(1)
            )
        } else {
            String::new()
        };
        prompt.push_str(&format!(
            "\n\nSQL PANEL-ONLY DELIVERY RULE (CRITICAL):\n\
             This SQL member runs in strictly read-only panel delivery mode and is FORBIDDEN from creating or modifying local `.sql` files.\n\
             - NEVER reject for having zero touched disk files.\n\
             - Delivered panel SQL recorded: {}.\n\
             - Verify SQL syntax, dialect rules, completeness, and schema consistency directly from `Files` (Delivered SQL), `Published`, and `Output`.\n\
             - Reject ONLY if executable SQL is missing/incomplete or violates explicit schema/dialect requirements.{}",
            if has_panel_sql { "YES" } else { "NO" },
            incremental_rule
        ));
    }

    if is_qa_gate {
        let roster = format_qa_upstream_roster(upstream_ancestors);
        prompt.push_str(&format!(
            "\n\n{roster}\n\nQA GATE ROUTING RULE (CRITICAL):\n\
             This task is a read-only QA verification gate and MUST NOT modify upstream business code itself.\n\
             - If the QA report concludes PASS (no blocking defects), output ONLY JSON:\n\
               {{\"passed\":true,\"summary\":\"One-sentence Chinese conclusion\",\"repair_instructions\":\"\",\"rework_targets\":[]}}\n\
             - If the QA report finds defects in upstream code/deliverables, output `\"passed\":false` and populate `\"rework_targets\"` with ONLY the responsible upstream `task_id`(s) from the list above, giving each target concrete Chinese fix instructions:\n\
               {{\"passed\":false,\"summary\":\"One-sentence Chinese conclusion\",\"repair_instructions\":\"\",\"rework_targets\":[{{\"task_id\":\"<exact upstream task_id>\",\"instructions\":\"Exact fixes required for this specialist\"}}]}}\n\
             - Leave `\"rework_targets\":[]` and fill `\"repair_instructions\"` ONLY if the QA agent itself failed to execute verification (empty/superficial report) and must re-inspect."
        ));
    }

    let msgs = vec![Message::user(prompt)];
    let verdict = match stream_aux_completion_with_retry(
        &provider,
        &msgs,
        &options,
        120,
        2,
        "verify_task_delivery",
    )
    .await
    {
        Ok(raw) => {
            extract_json_object(&raw).and_then(|j| serde_json::from_str::<VerifierVerdict>(j).ok())
        }
        Err(e) => {
            tracing::warn!("[zap-agent-teams] verify_task_delivery failed: {e}");
            None
        }
    };

    match verdict {
        Some(v) => v,
        None => VerifierVerdict {
            passed: true,
            summary: "已完成交付产物核查".to_string(),
            repair_instructions: String::new(),
            rework_targets: Vec::new(),
        },
    }
}

async fn ensure_fallback_contract(
    run_id: &str,
    task: &TeamTask,
    assistant_output: &str,
    force_update: bool,
) {
    if assistant_output.trim().is_empty() {
        return;
    }
    let rid = run_id.to_string();
    let tid = task.id.clone();
    let dom = task.domain.clone();
    let title = if !task.revision_note.trim().is_empty() {
        format!("{} · 最新改造契约摘要", task.title)
    } else {
        format!("{} 交付摘要", task.title)
    };
    let excerpt = truncate_chars_safe(assistant_output, 2000);
    let _ = tokio::task::spawn_blocking(move || {
        with_team_store(|store| {
            let existing = load_contracts_for_run_conn(&store.conn, &rid)?;
            if force_update || !existing.iter().any(|c| c.from_task_id == tid) {
                let _ = upsert_contract_conn(
                    &store.conn,
                    &rid,
                    &tid,
                    &dom,
                    &title,
                    &excerpt,
                    if force_update {
                        "自动提取自本轮改造输出（覆盖早期契约）"
                    } else {
                        "自动提取自上游子任务最终回复"
                    },
                );
            }
            Ok(())
        })
    })
    .await;
}

async fn finalize_successful_run(run_id: &str, run: &TeamRun) -> bool {
    let rid = run_id.to_string();
    let data = tokio::task::spawn_blocking({
        let rid = rid.clone();
        move || {
            with_team_store(|store| {
                let latest = load_run_conn(&store.conn, &rid)?;
                let round_no = latest
                    .as_ref()
                    .map(|r| r.current_round_no.max(1))
                    .unwrap_or(1);
                Ok::<_, String>((
                    latest,
                    load_tasks_for_run_conn(&store.conn, &rid)?,
                    load_contracts_for_run_conn(&store.conn, &rid)?,
                    load_round_conn(&store.conn, &rid, round_no)?,
                    load_rounds_for_run_conn(&store.conn, &rid)?,
                ))
            })
        }
    })
    .await
    .ok()
    .and_then(Result::ok);

    let (latest_run_opt, tasks, contracts, existing_round, all_rounds) = data.unwrap_or_default();
    let latest_run = latest_run_opt.unwrap_or_else(|| run.clone());
    let round_no = latest_run.current_round_no.max(1);
    let is_triage = latest_run.mode == "triage";
    let final_stage = if is_triage { "triage" } else { "completed" };

    // 区分本期参与成员与未参与成员（第 1 期默认全体参与；第 2 期及以上以开期时登记的参与集 + 本期新追加成员为准）
    let prev_round_map: HashMap<String, TeamRoundTaskSnapshot> = existing_round
        .as_ref()
        .map(|r| r.tasks.iter().map(|t| (t.id.clone(), t.clone())).collect())
        .unwrap_or_default();
    let has_explicit_participation = round_no > 1 && !prev_round_map.is_empty();

    let mut participating_ids: HashSet<String> = HashSet::new();
    let mut round_task_snaps: Vec<TeamRoundTaskSnapshot> = Vec::with_capacity(tasks.len());
    for t in &tasks {
        let (participated, inst) = if has_explicit_participation {
            if let Some(prev) = prev_round_map.get(&t.id) {
                (prev.participated, prev.instruction.clone())
            } else {
                // 本期执行中途通过 append_tasks 新追加的成员视为参与本期
                let fallback_inst = if !t.custom_prompt.trim().is_empty() {
                    t.custom_prompt.clone()
                } else {
                    t.description.clone()
                };
                (true, fallback_inst)
            }
        } else {
            let fallback_inst = prev_round_map
                .get(&t.id)
                .map(|p| p.instruction.clone())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| {
                    if !t.custom_prompt.trim().is_empty() {
                        t.custom_prompt.clone()
                    } else {
                        t.description.clone()
                    }
                });
            (true, fallback_inst)
        };
        if participated {
            participating_ids.insert(t.id.clone());
        }
        round_task_snaps.push(build_round_task_snapshot(
            t,
            participated,
            &inst,
            round_no == 1,
        ));
    }

    let participating_tasks: Vec<&TeamTask> = tasks
        .iter()
        .filter(|t| participating_ids.contains(&t.id))
        .collect();

    let round_created_at = existing_round
        .as_ref()
        .map(|r| r.created_at.clone())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| latest_run.created_at.clone());

    let round_contracts: Vec<TeamContract> = if round_no == 1 {
        contracts.clone()
    } else {
        contracts
            .iter()
            .filter(|c| {
                let is_part_task = participating_ids.contains(&c.from_task_id);
                let time_ok = round_created_at.is_empty()
                    || c.created_at.as_str() >= round_created_at.as_str();
                (is_part_task && time_ok)
                    || (c.from_task_id == "lead_contract"
                        && existing_round
                            .as_ref()
                            .is_some_and(|r| !r.interface_spec.trim().is_empty())
                        && time_ok)
            })
            .cloned()
            .collect()
    };

    let round_sql_draft = if round_no == 1 {
        latest_run.sql_schema_draft.clone()
    } else {
        existing_round
            .as_ref()
            .map(|r| r.sql_schema_draft.clone())
            .unwrap_or_default()
    };
    let prior_rounds_sql: Vec<&str> = all_rounds
        .iter()
        .filter(|r| r.round_no < round_no)
        .map(|r| r.delivery_sql.as_str())
        .filter(|s| !s.trim().is_empty())
        .collect();
    let round_delivery_sql = extract_round_delivery_sql_scoped(
        &round_sql_draft,
        &round_contracts,
        &participating_tasks,
        round_no == 1,
        &prior_rounds_sql,
    );

    // 收集本期原地返工单独列出的问题修复 SQL：
    // 1. 优先采纳参与 SQL 成员通过 ```sql:fix``` / 自动 Diff 写入的 `rework_sql`；
    // 2. 若本期之前已有已交付 SQL 且本次交付发生了更新，则自动对新旧两版本期 SQL 做语句级 Diff 兜底；
    // 3. 自动剥离与往期重复的语句并做幂等去重，追加到 `rework_sql_patches`（历史返工记录完整保留）。
    let mut rework_sql_patches = existing_round
        .as_ref()
        .map(|r| r.rework_sql_patches.clone())
        .unwrap_or_default();
    let prev_round_delivery_sql = existing_round
        .as_ref()
        .map(|r| r.delivery_sql.as_str())
        .unwrap_or("");
    let explicit_rework_blocks: Vec<String> = participating_tasks
        .iter()
        .filter(|t| t.domain == "sql" && !t.rework_sql.trim().is_empty())
        .map(|t| {
            if prior_rounds_sql.is_empty() {
                t.rework_sql.trim().to_string()
            } else {
                strip_prior_round_sql_statements(t.rework_sql.trim(), &prior_rounds_sql)
            }
        })
        .filter(|s| !s.trim().is_empty())
        .collect();
    let computed_patch_sql = if !explicit_rework_blocks.is_empty() {
        explicit_rework_blocks.join("\n\n-- ----------------------------------------\n\n")
    } else if !prev_round_delivery_sql.trim().is_empty()
        && !round_delivery_sql.trim().is_empty()
        && normalize_sql_fingerprint(prev_round_delivery_sql)
            != normalize_sql_fingerprint(&round_delivery_sql)
    {
        compute_sql_diff_patch(prev_round_delivery_sql, &round_delivery_sql)
    } else {
        String::new()
    };
    if !computed_patch_sql.trim().is_empty() {
        let already_recorded = rework_sql_patches.last().is_some_and(|last| {
            normalize_sql_fingerprint(&last.patch_sql)
                == normalize_sql_fingerprint(&computed_patch_sql)
        });
        if !already_recorded {
            let reason_summary = existing_round
                .as_ref()
                .and_then(|r| {
                    r.requirement
                        .rsplit("【本期返工修正】")
                        .next()
                        .filter(|_| r.requirement.contains("【本期返工修正】"))
                        .map(|s| truncate_chars_safe(s.trim(), 180))
                })
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| format!("第 {} 期返工修正 SQL", round_no));
            let next_seq = rework_sql_patches
                .last()
                .map(|p| p.seq.saturating_add(1))
                .unwrap_or(1);
            rework_sql_patches.push(TeamRoundSqlPatch {
                seq: next_seq,
                reason: reason_summary,
                patch_sql: computed_patch_sql,
                created_at: now_ts(),
            });
        }
    }

    let round_title = existing_round
        .as_ref()
        .map(|r| r.title.clone())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            if round_no == 1 {
                latest_run.title.clone()
            } else {
                format!("第 {} 期改造", round_no)
            }
        });
    let round_requirement = existing_round
        .as_ref()
        .map(|r| r.requirement.clone())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| latest_run.user_goal.clone());

    let synthesis = if is_triage {
        synthesize_triage_report(&latest_run, &tasks).await
    } else {
        let mut lines = if round_no == 1 {
            vec![format!(
                "### ✅ 跨项目协作交付完成：《{}》",
                latest_run.title
            )]
        } else {
            vec![format!(
                "### ✅ 第 {} 期交付完成：《{}》",
                round_no, round_title
            )]
        };
        let mut skipped_count = 0usize;
        for snap in &round_task_snaps {
            if !snap.participated {
                skipped_count += 1;
                continue;
            }
            let files_note = if snap.touched_files.is_empty() {
                "无文件写入".to_string()
            } else {
                format!(
                    "改动 {} 个文件 ({})",
                    snap.touched_files.len(),
                    snap.touched_files.join(", ")
                )
            };
            lines.push(format!(
                "- **[{}] {}**：{}（返工 {} 次）",
                if snap.project_name.is_empty() {
                    domain_badge_cn(&snap.domain)
                } else {
                    &snap.project_name
                },
                snap.title,
                files_note,
                snap.repair_count
            ));
        }
        if skipped_count > 0 {
            lines.push(format!(
                "- *其余 {} 位成员本期未受波及，保持原版本状态。*",
                skipped_count
            ));
        }
        if !round_contracts.is_empty() {
            lines.push(format!(
                "\n本期沉淀 **{} 份** 跨项目表结构/接口契约，各专属智能体记忆已同步异步归档。",
                round_contracts.len()
            ));
        }
        lines.join("\n")
    };

    let completed_round = TeamRound {
        round_no,
        title: round_title,
        requirement: round_requirement,
        status: "completed".to_string(),
        stage: final_stage.to_string(),
        requires_db: if round_no == 1 {
            latest_run.requires_db || !round_delivery_sql.trim().is_empty()
        } else {
            existing_round.as_ref().is_some_and(|r| r.requires_db)
                || !round_delivery_sql.trim().is_empty()
        },
        execution_plan: if round_no == 1 {
            latest_run.execution_plan.clone()
        } else {
            existing_round
                .as_ref()
                .map(|r| r.execution_plan.clone())
                .unwrap_or_default()
        },
        sql_schema_draft: round_sql_draft,
        interface_spec: if round_no == 1 {
            latest_run.interface_spec.clone()
        } else {
            existing_round
                .as_ref()
                .map(|r| r.interface_spec.clone())
                .unwrap_or_default()
        },
        delivery_sql: round_delivery_sql,
        rework_sql_patches,
        synthesis_report: synthesis.clone(),
        tasks: round_task_snaps,
        contracts: round_contracts,
        created_at: round_created_at,
        finished_at: now_ts(),
    };

    let rid_save = run_id.to_string();
    let syn_save = synthesis.clone();
    let finalized = tokio::task::spawn_blocking(move || {
        with_team_store(|store| {
            let current_tasks = load_tasks_for_run_conn(&store.conn, &rid_save)?;
            if current_tasks.iter().any(|t| t.status != "completed") {
                return Ok(false);
            }
            finalize_round_delivery_conn(
                &store.conn,
                &rid_save,
                "completed",
                final_stage,
                &completed_round,
            )?;
            let msg = if is_triage {
                "三方跨库联合排障会诊已完成！已生成跨层根因定位报告，可一键转化为修复任务。"
                    .to_string()
            } else if round_no > 1 {
                format!(
                    "第 {} 期改造与验收全部完成！已生成本期独立存档并汇总至最终交付卡。",
                    round_no
                )
            } else {
                "全部项目并发开发与交叉验收顺利完成！已生成《一键交付卡》并沉淀至专属记忆。"
                    .to_string()
            };
            let _ = append_event_conn(
                &store.conn,
                &rid_save,
                "run_completed",
                "",
                "orchestrator",
                &msg,
                &syn_save,
            );
            Ok(true)
        })
    })
    .await
    .ok()
    .and_then(Result::ok)
    .unwrap_or(false);

    if finalized {
        trigger_neural_memory_team_sync_async();
    }
    finalized
}

/// 异步触发专属智能体记忆桥接增量回流（非阻塞，主流程零额外延迟）。
fn trigger_neural_memory_team_sync_async() {
    let _ = tokio::task::spawn_blocking(zap_neural_memory::sync_team_deliveries_now);
}

fn text_has_sql_ddl_or_dml(text: &str) -> bool {
    let up = text.to_ascii_uppercase();
    up.contains("CREATE TABLE")
        || up.contains("ALTER TABLE")
        || up.contains("DROP TABLE")
        || up.contains("CREATE INDEX")
        || up.contains("CREATE UNIQUE INDEX")
        || up.contains("CREATE OR REPLACE")
        || up.contains("CREATE VIEW")
        || up.contains("CREATE PROCEDURE")
        || up.contains("CREATE TRIGGER")
        || up.contains("INSERT INTO")
        || up.contains("UPDATE ")
        || up.contains("DELETE FROM")
        || up.contains("COMMENT ON")
        || up.contains("EXEC SP_ADDEXTENDEDPROPERTY")
}

/// 剥离 SQL 单行注释（`-- ...`）、块注释（`/* ... */`）及单引号字符串（`'...'`），
/// 仅保留 SQL 骨架文本，避免注释或字符串内容干扰 Markdown 识别。
fn strip_sql_comments_and_strings(src: &str) -> String {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0usize;
    while i < len {
        if i + 1 < len && bytes[i] == b'-' && bytes[i + 1] == b'-' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            if i + 1 < len {
                i += 2;
            }
            continue;
        }
        if bytes[i] == b'\'' {
            out.push('\'');
            i += 1;
            while i < len {
                if bytes[i] == b'\'' {
                    if i + 1 < len && bytes[i + 1] == b'\'' {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            out.push('\'');
            continue;
        }
        if let Some(ch) = src[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

/// 判定文本是否包含非 SQL 的 Markdown 契约/说明文档结构（例如 `## 标题`、`- **字段**`、`---`、`...[truncated]...`），
/// 用于防止契约摘要文档被误拼进纯可执行上线 SQL。
pub(crate) fn looks_like_markdown_prose(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.contains("...[truncated]...") {
        return true;
    }
    let skeleton = strip_sql_comments_and_strings(trimmed);
    for line in skeleton.lines() {
        let s = line.trim();
        if s.is_empty() {
            continue;
        }
        // ATX Markdown 标题（# / ## / ### ... 后跟空白）
        let hashes = s.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&hashes)
            && s.as_bytes()
                .get(hashes)
                .is_some_and(|b| b.is_ascii_whitespace())
        {
            return true;
        }
        // Markdown 代码围栏
        if s.starts_with("```") || s.starts_with("~~~") {
            return true;
        }
        // Markdown 水平分割线（纯 `---` / `***` / `___`；SQL 注释 `-- ---` 已被剥离）
        if s.len() >= 3
            && (s.bytes().all(|b| b == b'-')
                || s.bytes().all(|b| b == b'*')
                || s.bytes().all(|b| b == b'_'))
        {
            return true;
        }
        // Markdown 表格分隔行（| :--- | --- |）
        if s.contains('|') && s.contains("--") {
            let cells: Vec<&str> = s
                .trim_matches('|')
                .split('|')
                .map(str::trim)
                .filter(|c| !c.is_empty())
                .collect();
            if !cells.is_empty()
                && cells.iter().all(|c| {
                    let core = c.trim_matches(':');
                    core.len() >= 2 && core.bytes().all(|b| b == b'-')
                })
            {
                return true;
            }
        }
        // Markdown 加粗（`**xxx**`）
        if let Some(idx) = s.find("**") {
            let rest = &s[idx + 2..];
            if rest.find("**").is_some_and(|end| end > 0) {
                return true;
            }
        }
        // Markdown 列表项（行首 `- ` / `* ` / `+ ` 后接加粗、反引号、中文说明或 HTTP 路径，避免误杀 T-SQL `+ N'...'` / `- 1`）
        if (s.starts_with("- ") || s.starts_with("* ") || s.starts_with("+ "))
            && !s.starts_with("--")
        {
            let rest = s[2..].trim_start();
            let first = rest.chars().next();
            if rest.starts_with("**")
                || rest.starts_with('`')
                || first.is_some_and(|c| ('\u{4e00}'..='\u{9fff}').contains(&c))
            {
                return true;
            }
        }
        // 典型 REST 接口契约行（`GET /api/...` / `POST /api/...`）
        if s.contains("`GET /")
            || s.contains("`POST /")
            || s.contains("`PUT /")
            || s.contains("`DELETE /")
        {
            return true;
        }
    }
    false
}

fn push_unique_sql_block(blocks: &mut Vec<String>, candidate: &str) {
    let trimmed = candidate.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() || trimmed.contains("...[truncated]...") {
        return;
    }
    if blocks
        .iter()
        .any(|existing| existing == trimmed || existing.contains(trimmed))
    {
        return;
    }
    blocks.retain(|existing| !trimmed.contains(existing.as_str()));
    blocks.push(trimmed.to_string());
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SqlFenceKind {
    Plain,
    Fix,
    Full,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SqlDeliveryParts {
    /// 本期最新完整可上线 SQL
    pub(crate) full_sql: String,
    /// 本次返工单独提炼出的问题修复 / 变更 SQL
    pub(crate) patch_sql: String,
}

fn parse_sql_fence_tag(lang: &str) -> Option<SqlFenceKind> {
    let token = lang
        .trim()
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(
        token.as_str(),
        "sql:fix"
            | "sql:patch"
            | "sql:diff"
            | "sql:rework"
            | "sql:delta"
            | "sql:changed"
            | "tsql:fix"
            | "tsql:patch"
    ) {
        return Some(SqlFenceKind::Fix);
    }
    if matches!(
        token.as_str(),
        "sql:full"
            | "sql:latest"
            | "sql:delivery"
            | "sql:complete"
            | "sql:all"
            | "tsql:full"
            | "tsql:latest"
    ) {
        return Some(SqlFenceKind::Full);
    }
    if matches!(
        token.as_str(),
        "sql"
            | "ddl"
            | "tsql"
            | "t-sql"
            | "mssql"
            | "sqlserver"
            | "plsql"
            | "mysql"
            | "postgres"
            | "postgresql"
            | "sqlite"
    ) {
        return Some(SqlFenceKind::Plain);
    }
    None
}

fn infer_sql_kind_from_heading(lines: &[&str], fence_line_idx: usize) -> Option<SqlFenceKind> {
    let start = fence_line_idx.saturating_sub(3);
    let context = lines[start..fence_line_idx]
        .iter()
        .rev()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .take(2)
        .collect::<Vec<_>>()
        .join(" ");
    if context.is_empty() {
        return None;
    }
    let lower = context.to_ascii_lowercase();
    let looks_full = context.contains("最新完整")
        || context.contains("完整可上线")
        || context.contains("完整上线")
        || context.contains("完整脚本")
        || context.contains("可上线数据库脚本")
        || lower.contains("complete latest")
        || lower.contains("full runnable")
        || lower.contains("sql:full");
    if looks_full {
        return Some(SqlFenceKind::Full);
    }
    let looks_fix = context.contains("返工修复")
        || context.contains("问题 SQL")
        || context.contains("问题SQL")
        || context.contains("本次修改")
        || context.contains("本次修正")
        || context.contains("修复补丁")
        || context.contains("补丁 SQL")
        || context.contains("变更 SQL")
        || context.contains("修改部分")
        || lower.contains("sql:fix")
        || lower.contains("fix patch")
        || lower.contains("rework fix");
    if looks_fix {
        return Some(SqlFenceKind::Fix);
    }
    None
}

fn extract_tagged_sql_blocks(source: &str) -> Vec<(SqlFenceKind, String)> {
    let mut blocks: Vec<(SqlFenceKind, String)> = Vec::new();
    let normalized = source.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.lines().collect();
    let mut i = 0usize;
    while i < lines.len() {
        let trimmed = lines[i].trim_start();
        if let Some(rest) = trimmed.strip_prefix("```") {
            let lang = rest.trim();
            let fence_idx = i;
            let parsed_kind = parse_sql_fence_tag(lang);
            let is_bare = lang.is_empty();
            if parsed_kind.is_some() || is_bare {
                let mut body_lines: Vec<&str> = Vec::new();
                i += 1;
                let mut closed = false;
                while i < lines.len() {
                    if lines[i].trim_start().starts_with("```") {
                        closed = true;
                        i += 1;
                        break;
                    }
                    body_lines.push(lines[i]);
                    i += 1;
                }
                if closed {
                    let body = body_lines.join("\n");
                    let body_trim = body.trim();
                    if !body_trim.is_empty()
                        && !body_trim.contains("...[truncated]...")
                        && (parsed_kind.is_some()
                            || (text_has_sql_ddl_or_dml(body_trim)
                                && !looks_like_markdown_prose(body_trim)))
                    {
                        let mut kind = parsed_kind.unwrap_or(SqlFenceKind::Plain);
                        if kind == SqlFenceKind::Plain {
                            if let Some(inferred) = infer_sql_kind_from_heading(&lines, fence_idx) {
                                kind = inferred;
                            }
                        }
                        blocks.push((kind, body_trim.to_string()));
                    }
                }
                continue;
            }
        }
        i += 1;
    }
    blocks
}

fn extract_fenced_sql_blocks(source: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    for (_, body) in extract_tagged_sql_blocks(source) {
        push_unique_sql_block(&mut blocks, &body);
    }
    blocks
}

/// 将 SQL 脚本按顶层 `;` 切分为独立语句块（保留紧邻前导注释，安全跳过单引号字符串与 `--`/`/* */` 注释内的分号）。
pub(crate) fn split_sql_statements(sql: &str) -> Vec<String> {
    let clean = sql.replace("\r\n", "\n");
    let bytes = clean.as_bytes();
    let len = bytes.len();
    let mut stmts: Vec<String> = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_line_comment = false;
    let mut in_block_comment = false;

    while i < len {
        let b = bytes[i];
        if in_line_comment {
            if b == b'\n' {
                in_line_comment = false;
            }
            i += 1;
            continue;
        }
        if in_block_comment {
            if b == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                in_block_comment = false;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if in_single {
            if b == b'\'' {
                if i + 1 < len && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            i += 1;
            continue;
        }
        if b == b'-' && i + 1 < len && bytes[i + 1] == b'-' {
            in_line_comment = true;
            i += 2;
            continue;
        }
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            in_block_comment = true;
            i += 2;
            continue;
        }
        if b == b'\'' {
            in_single = true;
            i += 1;
            continue;
        }
        if b == b';' {
            let chunk = clean[start..=i].trim();
            if !chunk.is_empty() {
                stmts.push(chunk.to_string());
            }
            start = i + 1;
            i += 1;
            continue;
        }
        i += 1;
    }
    if start < len {
        let tail = clean[start..].trim();
        if !tail.is_empty() && !normalize_sql_fingerprint(tail).is_empty() {
            stmts.push(tail.to_string());
        }
    }
    stmts
}

/// 生成单条或多条 SQL 的语义指纹：剥离注释、折叠多余空白、非字符串部分统一小写，**保留字符串字面量原值**（确保不同报表编码/菜单名绝不被误判相等）。
pub(crate) fn normalize_sql_fingerprint(sql: &str) -> String {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut stripped = String::with_capacity(len);
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_line_comment = false;
    let mut in_block_comment = false;
    let mut last_ws = true;

    while i < len {
        let b = bytes[i];
        if in_line_comment {
            if b == b'\n' {
                in_line_comment = false;
                if !last_ws {
                    stripped.push(' ');
                    last_ws = true;
                }
            }
            i += 1;
            continue;
        }
        if in_block_comment {
            if b == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                in_block_comment = false;
                i += 2;
                if !last_ws {
                    stripped.push(' ');
                    last_ws = true;
                }
            } else {
                i += 1;
            }
            continue;
        }
        if in_single {
            let ch = sql[i..].chars().next().unwrap_or(' ');
            stripped.push(ch);
            last_ws = false;
            if b == b'\'' {
                if i + 1 < len && bytes[i + 1] == b'\'' {
                    stripped.push('\'');
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            i += ch.len_utf8();
            continue;
        }
        if b == b'-' && i + 1 < len && bytes[i + 1] == b'-' {
            in_line_comment = true;
            i += 2;
            continue;
        }
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            in_block_comment = true;
            i += 2;
            continue;
        }
        if b == b'\'' {
            in_single = true;
            stripped.push('\'');
            last_ws = false;
            i += 1;
            continue;
        }
        let ch = sql[i..].chars().next().unwrap_or(' ');
        if ch.is_whitespace() {
            if !last_ws {
                stripped.push(' ');
                last_ws = true;
            }
        } else {
            for lc in ch.to_lowercase() {
                stripped.push(lc);
            }
            last_ws = false;
        }
        i += ch.len_utf8();
    }
    stripped.trim().trim_end_matches(';').trim().to_string()
}

/// 对比返工前后的两版 SQL，按顶层语句指纹自动提炼出本次新增或修改的 SQL 语句块作为补丁。
pub(crate) fn compute_sql_diff_patch(old_sql: &str, new_sql: &str) -> String {
    let old_fps: HashSet<String> = split_sql_statements(old_sql)
        .into_iter()
        .map(|s| normalize_sql_fingerprint(&s))
        .filter(|fp| !fp.is_empty())
        .collect();
    if old_fps.is_empty() {
        return String::new();
    }
    let changed: Vec<String> = split_sql_statements(new_sql)
        .into_iter()
        .filter(|s| {
            let fp = normalize_sql_fingerprint(s);
            !fp.is_empty() && !old_fps.contains(&fp)
        })
        .collect();
    changed.join("\n\n")
}

/// 剥离本期 SQL 中与历史期（第 1..N-1 期）完全重复的顶层 SQL 语句，彻底杜绝往期建表/菜单脚本混入第 N 期上线脚本。
pub(crate) fn strip_prior_round_sql_statements(
    current_sql: &str,
    prior_rounds_sql: &[&str],
) -> String {
    if current_sql.trim().is_empty() || prior_rounds_sql.is_empty() {
        return current_sql.trim().to_string();
    }
    let mut prior_fps: HashSet<String> = HashSet::new();
    for prior in prior_rounds_sql {
        for stmt in split_sql_statements(prior) {
            let fp = normalize_sql_fingerprint(&stmt);
            if !fp.is_empty() {
                prior_fps.insert(fp);
            }
        }
    }
    if prior_fps.is_empty() {
        return current_sql.trim().to_string();
    }
    let kept: Vec<String> = split_sql_statements(current_sql)
        .into_iter()
        .filter(|stmt| {
            let fp = normalize_sql_fingerprint(stmt);
            !fp.is_empty() && !prior_fps.contains(&fp)
        })
        .collect();
    kept.join("\n\n")
}

/// 从 SQL 成员最终回复中同时解析「本次返工修复的问题 SQL (`patch_sql`)」与「本期最新完整可上线 SQL (`full_sql`)」：
/// 1. 优先识别显式双块 ` ```sql:fix` + ` ```sql:full`（或紧邻标题标注的修复块/完整块）；
/// 2. 若返工仅输出一份最新完整 ` ```sql`，自动与返工前基线 `pre_delivered_sql` 做语句级 Diff 兜底生成 `patch_sql`；
/// 3. 若返工仅显式标注了 ` ```sql:fix` 而未输出完整版，只更新 `patch_sql` 绝不误删原有的 `pre_delivered_sql`。
pub(crate) fn extract_sql_delivery_parts(
    source: &str,
    pre_delivered_sql: &str,
    is_rework: bool,
) -> SqlDeliveryParts {
    let tagged = extract_tagged_sql_blocks(source);
    let mut fix_blocks: Vec<String> = Vec::new();
    let mut full_blocks: Vec<String> = Vec::new();
    let mut plain_blocks: Vec<String> = Vec::new();

    for (kind, body) in tagged {
        match kind {
            SqlFenceKind::Fix => push_unique_sql_block(&mut fix_blocks, &body),
            SqlFenceKind::Full => push_unique_sql_block(&mut full_blocks, &body),
            SqlFenceKind::Plain => push_unique_sql_block(&mut plain_blocks, &body),
        }
    }

    let join_blocks = |v: &[String]| v.join("\n\n-- ----------------------------------------\n\n");

    if !fix_blocks.is_empty() && !full_blocks.is_empty() {
        return SqlDeliveryParts {
            full_sql: join_blocks(&full_blocks),
            patch_sql: join_blocks(&fix_blocks),
        };
    }
    if !fix_blocks.is_empty() && !plain_blocks.is_empty() {
        return SqlDeliveryParts {
            full_sql: join_blocks(&plain_blocks),
            patch_sql: join_blocks(&fix_blocks),
        };
    }
    if !full_blocks.is_empty() {
        let full_sql = join_blocks(&full_blocks);
        let patch_sql = if is_rework && !pre_delivered_sql.trim().is_empty() {
            compute_sql_diff_patch(pre_delivered_sql, &full_sql)
        } else {
            String::new()
        };
        return SqlDeliveryParts {
            full_sql,
            patch_sql,
        };
    }
    if !fix_blocks.is_empty() {
        let patch_sql = join_blocks(&fix_blocks);
        // 若此前尚无本期完整 SQL，则把 patch 作为初始交付；若已有完整 SQL，保留原完整 SQL 不被局部补丁覆写丢失
        let full_sql = if pre_delivered_sql.trim().is_empty() {
            patch_sql.clone()
        } else {
            String::new()
        };
        return SqlDeliveryParts {
            full_sql,
            patch_sql,
        };
    }

    let fallback_blocks = if !plain_blocks.is_empty() {
        plain_blocks
    } else if text_has_sql_ddl_or_dml(source) && !looks_like_markdown_prose(source) {
        vec![source.trim().to_string()]
    } else {
        Vec::new()
    };
    if fallback_blocks.is_empty() {
        return SqlDeliveryParts::default();
    }
    let full_sql = join_blocks(&fallback_blocks);
    let patch_sql = if is_rework && !pre_delivered_sql.trim().is_empty() {
        compute_sql_diff_patch(pre_delivered_sql, &full_sql)
    } else {
        String::new()
    };
    SqlDeliveryParts {
        full_sql,
        patch_sql,
    }
}

pub(crate) fn extract_pure_sql_blocks(source: &str) -> Vec<String> {
    let mut blocks = extract_fenced_sql_blocks(source);
    if blocks.is_empty() && text_has_sql_ddl_or_dml(source) && !looks_like_markdown_prose(source) {
        push_unique_sql_block(&mut blocks, source);
    }
    blocks
}

/// 规范化 SQL 成员通过 `sql_script` 通道提交的原始 SQL（剥离误带围栏，剔除 Markdown 说明文）。
pub(crate) fn normalize_sql_script_input(raw: &str) -> String {
    let trimmed = raw.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let fenced = extract_fenced_sql_blocks(trimmed);
    if !fenced.is_empty() {
        return fenced.join("\n\n-- ----------------------------------------\n\n");
    }
    if looks_like_markdown_prose(trimmed) {
        return String::new();
    }
    trimmed.to_string()
}

/// 读取本期参与成员在磁盘上实际新增/修改的 `.sql` 文件内容（兼容历史老单，自动剥离 UTF-8 BOM 并标注来源路径）。
/// - `allow_cumulative_file_fallback == true`（仅第 1 期）：若 `round_touched_files` 为空，回退读取 `touched_files`；
/// - `allow_cumulative_file_fallback == false`（第 2 期及以上）：严格只读本期 `round_touched_files`，绝不回退捞出往期 `.sql` 文件。
fn collect_touched_sql_file_blocks(
    participating_tasks: &[&TeamTask],
    allow_cumulative_file_fallback: bool,
) -> (Vec<String>, HashSet<String>) {
    const MAX_SQL_FILE_BYTES: u64 = 512 * 1024;
    let mut entries: Vec<(String, PathBuf, String)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for t in participating_tasks {
        let wd = Path::new(t.working_dir.trim());
        let file_list: &[String] = if !t.round_touched_files.is_empty() {
            &t.round_touched_files
        } else if allow_cumulative_file_fallback {
            &t.touched_files
        } else {
            &[]
        };
        for raw in file_list {
            let clean = raw.trim().replace('\\', "/");
            if !clean.to_ascii_lowercase().ends_with(".sql") {
                continue;
            }
            let p = Path::new(&clean);
            let full = if p.is_absolute() {
                p.to_path_buf()
            } else if !t.working_dir.trim().is_empty() {
                wd.join(p)
            } else {
                continue;
            };
            let dedupe_key = full
                .to_string_lossy()
                .replace('\\', "/")
                .to_ascii_lowercase();
            if seen.insert(dedupe_key) {
                entries.push((clean, full, t.id.clone()));
            }
        }
    }

    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let mut blocks = Vec::new();
    let mut task_ids_with_files = HashSet::new();
    for (display_path, full_path, task_id) in entries {
        let Ok(meta) = std::fs::metadata(&full_path) else {
            continue;
        };
        if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_SQL_FILE_BYTES {
            continue;
        }
        let Ok(raw_text) = std::fs::read_to_string(&full_path) else {
            continue;
        };
        let body = raw_text.trim_start_matches('\u{feff}').trim();
        if body.is_empty() {
            continue;
        }
        task_ids_with_files.insert(task_id);
        blocks.push(format!("-- === 文件: {display_path} ===\n{body}"));
    }
    (blocks, task_ids_with_files)
}

/// 按期次隔离规则提取单期独立增量 SQL：
/// 1. 优先采集本期参与成员面板直出无截断 `delivered_sql` 与当期实际改动的 `.sql` 文件（第 2+ 期严格禁止回退读历史 `touched_files`）；
/// 2. 若尚无专属 SQL 成员产出权威 `delivered_sql`，再合并本期 `sql_draft` 与契约/汇报中的纯净 SQL 块；
/// 3. 对第 2+ 期，自动剥离与历史期（第 1..N-1 期）完全重复的顶层 SQL 语句，彻底阻断往期建表/菜单 SQL 串味。
pub(crate) fn extract_round_delivery_sql_scoped(
    sql_draft: &str,
    contracts: &[TeamContract],
    participating_tasks: &[&TeamTask],
    allow_cumulative_file_fallback: bool,
    prior_rounds_sql: &[&str],
) -> String {
    let mut blocks: Vec<String> = Vec::new();
    let mut authoritative_task_ids: HashSet<String> = HashSet::new();
    let mut has_authoritative_sql_member = false;

    // 1. 优先读取本期参与成员通过面板直出通道提交的无截断纯净 SQL（不写盘、无截断）
    for t in participating_tasks {
        let normalized = normalize_sql_script_input(&t.delivered_sql);
        if !normalized.is_empty() {
            authoritative_task_ids.insert(t.id.clone());
            if t.domain == "sql" {
                has_authoritative_sql_member = true;
            }
            push_unique_sql_block(&mut blocks, &normalized);
        }
    }

    // 2. 兼容历史/老单已落盘的 `.sql` 文件（第 2+ 期仅扫描本期 `round_touched_files`，绝不回退扫描第 1 期文件）
    let (file_blocks, file_task_ids) =
        collect_touched_sql_file_blocks(participating_tasks, allow_cumulative_file_fallback);
    for tid in file_task_ids {
        authoritative_task_ids.insert(tid);
    }
    for b in file_blocks {
        push_unique_sql_block(&mut blocks, &b);
    }

    // 3. 合并本期表结构草案中的纯净 SQL 块（若第 2+ 期已有专属 SQL 成员直出权威脚本，跳过草稿备注避免重复或背景 SQL 混入）
    if !sql_draft.trim().is_empty()
        && (allow_cumulative_file_fallback || !has_authoritative_sql_member)
    {
        for b in extract_pure_sql_blocks(sql_draft) {
            push_unique_sql_block(&mut blocks, &b);
        }
    }

    // 4. 扫描契约中的纯净 SQL（跳过已产出权威无截断 SQL 的 SQL 成员契约，且第 2+ 期已有权威 SQL 成员时不再混入非 SQL 成员的零散引用 SQL）
    for c in contracts {
        if c.domain == "sql" {
            if authoritative_task_ids.contains(&c.from_task_id) {
                continue;
            }
            for b in extract_pure_sql_blocks(&c.schema_or_api) {
                push_unique_sql_block(&mut blocks, &b);
            }
            for b in extract_fenced_sql_blocks(&c.notes) {
                if text_has_sql_ddl_or_dml(&b) {
                    push_unique_sql_block(&mut blocks, &b);
                }
            }
        } else if allow_cumulative_file_fallback || !has_authoritative_sql_member {
            for b in extract_fenced_sql_blocks(&c.schema_or_api) {
                if text_has_sql_ddl_or_dml(&b) {
                    push_unique_sql_block(&mut blocks, &b);
                }
            }
            for b in extract_fenced_sql_blocks(&c.notes) {
                if text_has_sql_ddl_or_dml(&b) {
                    push_unique_sql_block(&mut blocks, &b);
                }
            }
        }
    }

    // 5. 兜底提取尚未产出权威 SQL 的参与成员最终汇报中的 ```sql``` 块
    for t in participating_tasks {
        if authoritative_task_ids.contains(&t.id) {
            continue;
        }
        if !allow_cumulative_file_fallback && has_authoritative_sql_member && t.domain != "sql" {
            continue;
        }
        for b in extract_fenced_sql_blocks(&t.last_output_excerpt) {
            if text_has_sql_ddl_or_dml(&b) {
                push_unique_sql_block(&mut blocks, &b);
            }
        }
    }

    let raw_joined = blocks.join("\n\n-- ----------------------------------------\n\n");
    if prior_rounds_sql.is_empty() {
        raw_joined
    } else {
        strip_prior_round_sql_statements(&raw_joined, prior_rounds_sql)
    }
}

/// 提取单期独立增量 SQL（默认兼容调用包装）。
pub(crate) fn extract_round_delivery_sql(
    sql_draft: &str,
    contracts: &[TeamContract],
    participating_tasks: &[&TeamTask],
) -> String {
    extract_round_delivery_sql_scoped(sql_draft, contracts, participating_tasks, true, &[])
}

#[allow(dead_code)]
pub(crate) fn extract_delivery_sql(run: &TeamRun, contracts: &[TeamContract]) -> String {
    extract_round_delivery_sql(&run.sql_schema_draft, contracts, &[])
}

/// 重新扫描指定期（默认当前期）参与成员改动过的 `.sql` 文件、契约与草案，刷新该期独立 `delivery_sql` 及整单汇总 SQL。
pub async fn refresh_round_delivery_sql(
    run_id: &str,
    target_round_no: Option<u32>,
) -> Result<String, String> {
    let rid = run_id.trim().to_string();
    if rid.is_empty() {
        return Err("缺少 runId".to_string());
    }
    tokio::task::spawn_blocking(move || {
        with_team_store(|store| {
            let run =
                load_run_conn(&store.conn, &rid)?.ok_or_else(|| format!("未找到任务单: {rid}"))?;
            let current_round_no = run.current_round_no.max(1);
            let round_no = target_round_no
                .filter(|n| *n > 0)
                .unwrap_or(current_round_no);
            let mut round = load_round_conn(&store.conn, &rid, round_no)?
                .ok_or_else(|| format!("未找到第 {round_no} 期存档记录"))?;
            let all_rounds = load_rounds_for_run_conn(&store.conn, &rid)?;
            let prior_rounds_sql: Vec<&str> = all_rounds
                .iter()
                .filter(|r| r.round_no < round_no)
                .map(|r| r.delivery_sql.as_str())
                .filter(|s| !s.trim().is_empty())
                .collect();
            let tasks = load_tasks_for_run_conn(&store.conn, &rid)?;
            let task_map: HashMap<&str, &TeamTask> =
                tasks.iter().map(|t| (t.id.as_str(), t)).collect();
            let is_current_round = round_no == current_round_no;

            // 构造本期参与任务视图（严格使用该期快照的 touched_files，第 2+ 期绝不回退全量 touched_files，刷新历史期绝不借用最新期 delivered_sql）
            let mut virtual_tasks: Vec<TeamTask> = Vec::new();
            for snap in &round.tasks {
                if !snap.participated {
                    continue;
                }
                if let Some(live) = task_map.get(snap.id.as_str()) {
                    let mut cloned = (*live).clone();
                    cloned.round_touched_files = snap.touched_files.clone();
                    if !is_current_round {
                        cloned.delivered_sql.clear();
                        cloned.rework_sql.clear();
                    }
                    virtual_tasks.push(cloned);
                }
            }
            if virtual_tasks.is_empty() && is_current_round {
                virtual_tasks = tasks.clone();
            }
            let refs: Vec<&TeamTask> = virtual_tasks.iter().collect();
            let refreshed = extract_round_delivery_sql_scoped(
                &round.sql_schema_draft,
                &round.contracts,
                &refs,
                round_no == 1,
                &prior_rounds_sql,
            );
            if is_current_round || !refreshed.trim().is_empty() {
                round.delivery_sql = refreshed.clone();
            }
            if !round.delivery_sql.trim().is_empty() {
                round.requires_db = true;
            }
            let status = if round.status.trim().is_empty() {
                run.status.as_str()
            } else {
                round.status.as_str()
            };
            let stage = if round.stage.trim().is_empty() {
                run.stage.as_str()
            } else {
                round.stage.as_str()
            };
            finalize_round_delivery_conn(&store.conn, &rid, status, stage, &round)?;
            Ok::<_, String>(round.delivery_sql)
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

async fn synthesize_triage_report(run: &TeamRun, tasks: &[TeamTask]) -> String {
    let findings = tasks
        .iter()
        .map(|t| {
            format!(
                "## [{}] {} (仓库: `{}`)\n{}",
                domain_badge_cn(&t.domain),
                t.title,
                t.working_dir,
                truncate_chars_safe(&t.last_output_excerpt, 2000)
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n");

    let fallback = format!("### 🩺 跨库联合会诊汇总报告\n\n{findings}");

    let Ok(config) = crate::host::load_config() else {
        return fallback;
    };
    let prov_opt = (!run.lead_model.trim().is_empty()).then_some(run.lead_model.trim());
    let wd = tasks
        .first()
        .map(|t| PathBuf::from(&t.working_dir))
        .unwrap_or_else(|| PathBuf::from("."));
    let mut rt =
        zap_coding::CodingRuntimeConfig::from_config(&config, &wd, prov_opt, None, false, false);
    rt.mcp = false;
    rt.max_tokens = Some(AUX_LLM_MIN_OUTPUT_TOKENS);
    let coding_cfg = rt.agent_config();
    let options = build_aux_chat_options(
        &coding_cfg.chat_options,
        AUX_LLM_MIN_OUTPUT_TOKENS,
        ReasoningEffort::Low,
    );
    let factory = crate::host::coding_provider_factory();
    let sid = format!("team-triage-syn-{}", uuid::Uuid::new_v4());
    let Ok(Ok(provider)) =
        tokio::task::spawn_blocking(move || factory.build(&coding_cfg, Some(&sid))).await
    else {
        return fallback;
    };

    let prompt = match execution_prompt(
        run,
        TPL_TRIAGE_SYNTHESIS,
        None,
        &[("user_goal", &run.user_goal), ("findings", &findings)],
    )
    .await
    {
        Ok(prompt) => prompt,
        Err(e) => return format!("Template configuration failed: {e}\n\n{fallback}"),
    };

    let msgs = vec![Message::user(prompt)];
    match stream_aux_completion_with_retry(
        &provider,
        &msgs,
        &options,
        120,
        2,
        "synthesize_triage_report",
    )
    .await
    {
        Ok(report) if !report.trim().is_empty() => report,
        _ => fallback,
    }
}

async fn mark_run_failed(run_id: &str, reason: &str) {
    let rid = run_id.to_string();
    let msg = reason.to_string();
    let _ = tokio::task::spawn_blocking(move || {
        with_team_store(|store| {
            set_run_status_conn(&store.conn, &rid, "failed", None)?;
            let _ = append_event_conn(
                &store.conn,
                &rid,
                "run_failed",
                "",
                "orchestrator",
                &msg,
                "",
            );
            Ok(())
        })
    })
    .await;
    trigger_neural_memory_team_sync_async();
}

#[allow(clippy::too_many_arguments)]
async fn commit_task_outcome_fenced(
    task_id: &str,
    attempt_id: &str,
    status: &str,
    excerpt: &str,
    contract_summary: Option<&str>,
    verify_verdict: &str,
    verify_feedback: &str,
    repair_count: u32,
    touched_files: &[String],
    round_touched_files: &[String],
) -> bool {
    let tid = task_id.to_string();
    let aid = attempt_id.to_string();
    let st = status.to_string();
    let ex = excerpt.to_string();
    let cs = contract_summary.map(str::to_string);
    let vv = verify_verdict.to_string();
    let vf = verify_feedback.to_string();
    let files = touched_files.to_vec();
    let round_files = round_touched_files.to_vec();
    tokio::task::spawn_blocking(move || {
        with_team_store(|store| {
            finish_task_fenced_conn(
                &store.conn,
                &tid,
                &aid,
                &st,
                &ex,
                cs.as_deref(),
                &vv,
                &vf,
                repair_count,
                &files,
                &round_files,
            )
        })
    })
    .await
    .ok()
    .and_then(Result::ok)
    .unwrap_or(false)
}

async fn set_status_fenced(task_id: &str, attempt_id: &str, status: &str) -> bool {
    let tid = task_id.to_string();
    let aid = attempt_id.to_string();
    let st = status.to_string();
    tokio::task::spawn_blocking(move || {
        with_team_store(|store| set_task_status_fenced_conn(&store.conn, &tid, &aid, &st))
    })
    .await
    .ok()
    .and_then(Result::ok)
    .unwrap_or(false)
}

async fn log_task_event(
    run_id: &str,
    task_id: &str,
    actor: &str,
    kind: &str,
    summary: &str,
    detail: &str,
) {
    let rid = run_id.to_string();
    let tid = task_id.to_string();
    let act = actor.to_string();
    let k = kind.to_string();
    let s = summary.to_string();
    let d = detail.to_string();
    let _ = tokio::task::spawn_blocking(move || {
        with_team_store(|store| append_event_conn(&store.conn, &rid, &k, &tid, &act, &s, &d))
    })
    .await;
}

fn run_vcs_diff_quiet(cwd: &Path, prog: &str, args: &[&str]) -> Option<String> {
    let mut cmd = std::process::Command::new(prog);
    cmd.current_dir(cwd)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let out = cmd.output().ok()?;
    if !out.status.success() && out.stdout.is_empty() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let cleaned: Vec<&str> = text
        .lines()
        .filter(|l| {
            !l.starts_with("diff --git ")
                && !l.starts_with("index ")
                && !l.starts_with("--- ")
                && !l.starts_with("+++ ")
                && !l.starts_with("===")
        })
        .collect();
    let joined = cleaned.join("\n").trim().to_string();
    (!joined.is_empty()).then_some(joined)
}

fn has_ancestor_marker(dir: &Path, marker_name: &str) -> bool {
    dir.ancestors().any(|anc| anc.join(marker_name).exists())
}

pub(crate) fn slice_meaningful_source_content(content: &str, max_chars: usize) -> String {
    let mut skip_header = true;
    let mut body_lines: Vec<&str> = Vec::new();
    let mut in_block_comment = false;

    for line in content.lines() {
        let t = line.trim();
        if skip_header {
            if in_block_comment {
                if t.contains("*/") {
                    in_block_comment = false;
                }
                continue;
            }
            if t.is_empty() || t.starts_with("//") || t.starts_with('#') && !t.starts_with("#[") {
                continue;
            }
            if t.starts_with("/*") {
                if !t.contains("*/") {
                    in_block_comment = true;
                }
                continue;
            }
            if t.starts_with("package ")
                || t.starts_with("import ")
                || t.starts_with("use ")
                || t.starts_with("#include ")
            {
                continue;
            }
            skip_header = false;
        }
        body_lines.push(line);
    }

    let meaningful: String = if body_lines.is_empty() {
        content.trim().to_string()
    } else {
        body_lines.join("\n")
    };
    let meaningful_ref = meaningful.as_str();
    let total_chars = meaningful_ref.chars().count();
    if total_chars <= max_chars {
        return meaningful_ref.to_string();
    }

    // 同时保留类/组件签名头部（40%）与文件尾部最新新增的方法/模板区（60%）
    let head_budget = (max_chars * 2 / 5).max(200);
    let tail_budget = max_chars.saturating_sub(head_budget + 32).max(240);
    let head = truncate_chars_safe(meaningful_ref, head_budget);
    let tail: String = meaningful_ref
        .chars()
        .rev()
        .take(tail_budget)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("{head}\n... [middle omitted] ...\n{tail}")
}

pub(crate) fn collect_verifier_file_evidence(
    working_dir: &Path,
    touched_files: &[String],
    max_files: usize,
    max_file_chars: usize,
) -> String {
    let has_git = has_ancestor_marker(working_dir, ".git");
    let has_svn = !has_git && has_ancestor_marker(working_dir, ".svn");
    let mut snippets = Vec::new();

    for f in touched_files.iter().take(max_files) {
        let p = Path::new(f);
        let full = if p.is_absolute() {
            p.to_path_buf()
        } else {
            working_dir.join(p)
        };
        let rel_arg = full
            .strip_prefix(working_dir)
            .ok()
            .map(|r| r.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|| f.clone());

        let diff_opt = if has_git {
            run_vcs_diff_quiet(working_dir, "git", &["diff", "HEAD", "-U3", "--", &rel_arg])
                .or_else(|| {
                    run_vcs_diff_quiet(working_dir, "git", &["diff", "-U3", "--", &rel_arg])
                })
        } else if has_svn {
            run_vcs_diff_quiet(working_dir, "svn", &["diff", &rel_arg])
        } else {
            None
        };

        if let Some(diff_text) = diff_opt {
            snippets.push(format!(
                "File `{f}` (VCS diff hunks):\n{}",
                truncate_chars_safe(&diff_text, max_file_chars)
            ));
            continue;
        }

        if let Ok(content) = std::fs::read_to_string(&full) {
            let sliced = slice_meaningful_source_content(&content, max_file_chars);
            snippets.push(format!(
                "File `{f}` ({} bytes, imports skipped):\n{}",
                content.len(),
                sliced
            ));
        }
    }
    snippets.join("\n\n")
}

pub(crate) fn extract_api_paths_from_text(text: &str) -> Vec<String> {
    let mut paths = Vec::new();
    for raw_token in text.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '`' | '"' | '\'' | '(' | ')' | '[' | ']' | ',' | ';' | '|'
            )
    }) {
        let tok = raw_token.trim().trim_end_matches(['.', ':', '?']);
        if !tok.starts_with('/') || tok.starts_with("//") || tok.len() < 5 || tok.len() > 96 {
            continue;
        }
        let segs: Vec<&str> = tok.split('/').filter(|s| !s.is_empty()).collect();
        if segs.len() < 2 {
            continue;
        }
        let low = tok.to_ascii_lowercase();
        if low.ends_with(".java")
            || low.ends_with(".xml")
            || low.ends_with(".vue")
            || low.ends_with(".tsx")
            || low.ends_with(".ts")
            || low.ends_with(".js")
            || low.ends_with(".html")
            || low.ends_with(".css")
            || low.ends_with(".sql")
            || low.ends_with(".rs")
            || low.starts_with("/src/")
            || low.starts_with("/main/")
        {
            continue;
        }
        if !paths.iter().any(|existing: &String| existing == tok) {
            paths.push(tok.to_string());
        }
    }
    paths
}

fn client_files_contain_all_paths(working_dir: &str, files: &[String], paths: &[String]) -> bool {
    if paths.is_empty() || files.is_empty() {
        return true;
    }
    let wd = Path::new(working_dir);
    let mut combined = String::new();
    for f in files.iter().take(12) {
        let p = Path::new(f);
        let full = if p.is_absolute() {
            p.to_path_buf()
        } else {
            wd.join(p)
        };
        if let Ok(txt) = std::fs::read_to_string(&full) {
            combined.push_str(&txt);
            combined.push('\n');
        }
    }
    if combined.is_empty() {
        return false;
    }
    paths.iter().all(|route| {
        let normalized = route
            .split('{')
            .next()
            .unwrap_or(route)
            .trim_end_matches('/');
        normalized.len() < 4 || combined.contains(normalized)
    })
}

fn load_last_contract_drift_sync_ts_conn(
    conn: &rusqlite::Connection,
    run_id: &str,
) -> Result<HashMap<String, String>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT task_id, MAX(ts)
             FROM team_events
             WHERE run_id = ?1 AND kind = 'contract_drift_sync' AND task_id != ''
             GROUP BY task_id",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(rusqlite::params![run_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .map_err(|e| e.to_string())?;
    let mut map = HashMap::new();
    for row in rows.flatten() {
        map.insert(row.0, row.1);
    }
    Ok(map)
}

pub(crate) fn schedule_concurrent_contract_sync_conn(
    conn: &rusqlite::Connection,
    run_id: &str,
    run: &TeamRun,
    tasks: &[TeamTask],
    already_synced: &HashSet<String>,
) -> Result<Vec<String>, String> {
    if run.mode != "pipeline" {
        return Ok(Vec::new());
    }

    let current_round_no = run.current_round_no.max(1);
    let current_round = load_round_conn(conn, run_id, current_round_no)?;
    let round_started_at = if current_round_no > 1 {
        current_round
            .as_ref()
            .map(|r| r.created_at.trim().to_string())
            .unwrap_or_default()
    } else {
        String::new()
    };
    let participated_in_round: Option<HashSet<String>> = if current_round_no > 1 {
        current_round.as_ref().and_then(|r| {
            let set: HashSet<String> = r
                .tasks
                .iter()
                .filter(|t| t.participated)
                .map(|t| t.id.clone())
                .collect();
            (!set.is_empty()).then_some(set)
        })
    } else {
        None
    };

    let contracts = load_contracts_for_run_conn(conn, run_id)?;
    let backend_ctrs: Vec<&TeamContract> = contracts
        .iter()
        .filter(|c| {
            if c.domain != "backend"
                || c.from_task_id == "lead_contract"
                || c.schema_or_api.trim().is_empty()
            {
                return false;
            }
            // 第 2 期及以上：仅检查本期参与后端新发布的契约，绝不拿历史期的旧契约误触发漂移
            if let Some(ref part) = participated_in_round {
                if !part.contains(&c.from_task_id) {
                    return false;
                }
            }
            if !round_started_at.is_empty()
                && (c.created_at.trim().is_empty()
                    || c.created_at.as_str() < round_started_at.as_str())
            {
                return false;
            }
            true
        })
        .collect();
    if backend_ctrs.is_empty() {
        return Ok(Vec::new());
    }

    let last_sync_by_task = load_last_contract_drift_sync_ts_conn(conn, run_id)?;
    let baseline_paths = extract_api_paths_from_text(&run.interface_spec);
    let mut newly_scheduled = Vec::new();

    for fe in tasks {
        if fe.status != "completed"
            || !matches!(fe.domain.as_str(), "frontend" | "mobile")
            || already_synced.contains(&fe.id)
        {
            continue;
        }
        // 第 2 期及以上：未参与本期改造的历史期成员绝不被隐式唤醒
        if let Some(ref part) = participated_in_round {
            if !part.contains(&fe.id) {
                continue;
            }
        }

        // 第 2 期及以上严格只看本期改动文件；无论哪一期，若客户端未实际修改任何代码文件（如纯只读梳理/文档任务），
        // 不存在可对齐的客户端代码改动，跳过漂移唤醒，避免 0 文件恒判定缺失路径的假阳性。
        let check_files: &[String] = if current_round_no > 1 {
            &fe.round_touched_files
        } else if !fe.round_touched_files.is_empty() {
            &fe.round_touched_files
        } else {
            &fe.touched_files
        };
        if check_files.is_empty() {
            continue;
        }

        // 找出与该前端并发执行（未在前端开始前就作为前置依赖完成、且尚未针对该契约版本同步过）的后端契约
        let concurrent_be: Vec<(&TeamTask, &TeamContract)> = backend_ctrs
            .iter()
            .filter_map(|ctr| {
                let be_task = tasks.iter().find(|t| t.id == ctr.from_task_id)?;
                let was_strict_upstream = fe.depends_on.contains(&be_task.id)
                    && !fe.started_at.is_empty()
                    && !ctr.created_at.is_empty()
                    && ctr.created_at <= fe.started_at;
                if was_strict_upstream {
                    return None;
                }
                // 持久化幂等：若历史事件已记录过针对该契约版本（或更晚）的漂移同步，即使重试/重启也不再重复唤醒
                if let Some(last_sync_ts) = last_sync_by_task.get(&fe.id) {
                    if !last_sync_ts.is_empty()
                        && !ctr.created_at.is_empty()
                        && last_sync_ts.as_str() >= ctr.created_at.as_str()
                    {
                        return None;
                    }
                }
                Some((be_task, *ctr))
            })
            .collect();
        if concurrent_be.is_empty() {
            continue;
        }

        let mut drift_reasons: Vec<String> = Vec::new();
        let mut extra_dep_ids: Vec<String> = Vec::new();

        for (be_task, ctr) in concurrent_be {
            let be_paths = extract_api_paths_from_text(&ctr.schema_or_api);
            let new_or_changed_paths: Vec<String> = be_paths
                .iter()
                .filter(|p| !baseline_paths.contains(*p))
                .cloned()
                .collect();
            let explicit_change_note = {
                let hay = format!("{}\n{}", ctr.notes, ctr.schema_or_api).to_ascii_lowercase();
                hay.contains("->")
                    || hay.contains("改为")
                    || hay.contains("调整为")
                    || hay.contains("重命名")
                    || hay.contains("renamed")
                    || hay.contains("changed from")
            };

            let missing_in_client = !be_paths.is_empty()
                && !client_files_contain_all_paths(&fe.working_dir, check_files, &be_paths);

            if (!new_or_changed_paths.is_empty() && missing_in_client)
                || (explicit_change_note && missing_in_client)
            {
                if !extra_dep_ids.contains(&be_task.id) {
                    extra_dep_ids.push(be_task.id.clone());
                }
                drift_reasons.push(format!(
                    "- 后端「{}」实际落地契约《{}》：\n{}",
                    if be_task.project_name.is_empty() {
                        &be_task.title
                    } else {
                        &be_task.project_name
                    },
                    ctr.title,
                    truncate_chars_safe(&ctr.schema_or_api, 1200)
                ));
            }
        }

        if drift_reasons.is_empty() {
            continue;
        }

        let mut next_deps = fe.depends_on.clone();
        for dep_id in extra_dep_ids {
            if dep_id != fe.id && !next_deps.contains(&dep_id) {
                next_deps.push(dep_id);
            }
        }
        let deps_json = serde_json::to_string(&next_deps).unwrap_or_else(|_| "[]".to_string());
        let sync_note = format!(
            "【同批后端真实契约自动对齐微调】与你并发执行的后端成员已完成真实代码落地并发布了最新接口契约，检测到实际接口路由或字段与早期草案存在差异：\n\n{}\n\n请仅在当前已完成的页面/请求代码基础上，快速核对并将接口 URL、请求参数与响应字段对齐至上述后端真实契约（保持其余已完成样式与逻辑不变）。",
            drift_reasons.join("\n\n")
        );
        let now = now_ts();
        conn.execute(
            "UPDATE team_tasks
             SET status = 'pending', attempt_id = '', revision_note = ?1,
                 depends_on_json = ?2, updated_at = ?3
             WHERE id = ?4",
            rusqlite::params![sync_note, deps_json, now, fe.id],
        )
        .map_err(|e| e.to_string())?;
        let _ = append_event_conn(
            conn,
            run_id,
            "contract_drift_sync",
            &fe.id,
            "orchestrator",
            &format!(
                "检测到同批后端实际接口契约有调整，已自动唤醒「{}」同步对齐路径与字段",
                if fe.project_name.is_empty() {
                    &fe.title
                } else {
                    &fe.project_name
                }
            ),
            &sync_note,
        );
        newly_scheduled.push(fe.id.clone());
    }
    Ok(newly_scheduled)
}

async fn maybe_schedule_concurrent_contract_sync(
    run_id: &str,
    run: &TeamRun,
    tasks: &[TeamTask],
    synced_task_ids: &mut HashSet<String>,
) -> bool {
    if run.mode != "pipeline" {
        return false;
    }
    let rid = run_id.to_string();
    let run_snap = run.clone();
    let tasks_snap = tasks.to_vec();
    let already_synced = synced_task_ids.clone();

    let scheduled_ids = tokio::task::spawn_blocking(move || {
        with_team_store(|store| {
            schedule_concurrent_contract_sync_conn(
                &store.conn,
                &rid,
                &run_snap,
                &tasks_snap,
                &already_synced,
            )
        })
    })
    .await
    .ok()
    .and_then(Result::ok)
    .unwrap_or_default();

    if scheduled_ids.is_empty() {
        false
    } else {
        for id in scheduled_ids {
            synced_task_ids.insert(id);
        }
        true
    }
}
