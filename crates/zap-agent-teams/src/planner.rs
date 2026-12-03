//! `zap-agent-teams` 智能拆单规划器（AI Lead Planner + 领域智能体与项目目录自动预填 + 排障转修复流水线）。

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use super::prompts::{
    extract_compact_sql_ddl, inspect_repo_conventions, render_template_single_pass,
    resolve_effective_template, TPL_LEAD_INTERFACE_SPEC, TPL_LEAD_PLANNER_PIPELINE,
    TPL_LEAD_PLANNER_TRIAGE,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use serde::Deserialize;
use tokio_util::sync::CancellationToken;
use zap_kernel::message::{ImageContent, Message};
use zap_kernel::provider::{ChatOptions, LlmProvider, ReasoningEffort, ToolChoice};
use zap_kernel::stream::StreamEvent;

use crate::host::{HostChildTurnEvent, HostChildTurnRequest, HostProjectInfo, TeamHost};
use zap_neural_memory::NeuralAgent;

use super::lead_jobs::LeadAnalysisReporter;

use super::store::{
    append_event_conn, create_run_with_tasks_conn, load_config_conn, load_custom_projects_conn,
    load_role_presets_conn, load_run_detail_conn, load_tasks_for_run_conn,
    update_run_lead_session_conn, with_team_store,
};
use super::tools::{
    register_team_session_ctx, scan_peer_repo_evidence, unregister_team_session_ctx,
    ActiveTeamSessionCtx, TeamToolAccessMode,
};
use super::types::{
    clean_path_str, compute_and_assign_waves, domain_badge_cn, format_confirmed_clarifications,
    merge_bound_projects, new_team_id, normalize_domain, now_ts, path_to_clean_str,
    truncate_chars_safe, PlanClarificationItem, RoleBindingPreset, TeamContract, TeamImage,
    TeamProjectPreset, TeamRound, TeamRun, TeamRunDetail, TeamTask,
};

fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize)]
pub(crate) struct LlmClarificationItem {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) id: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) question: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) options: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) recommended: usize,
}

#[derive(Debug, Deserialize)]
pub(crate) struct LlmPlanOutput {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) title: String,
    #[serde(
        default,
        alias = "requiresDb",
        deserialize_with = "deserialize_null_default"
    )]
    pub(crate) requires_db: bool,
    #[serde(
        default,
        alias = "analysis",
        alias = "executionPlan",
        deserialize_with = "deserialize_null_default"
    )]
    pub(crate) execution_plan: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) clarifications: Vec<LlmClarificationItem>,
    #[serde(
        default,
        alias = "agents",
        deserialize_with = "deserialize_null_default"
    )]
    pub(crate) tasks: Vec<LlmPlannedTask>,
}

fn normalize_llm_clarifications(raw: Vec<LlmClarificationItem>) -> Vec<PlanClarificationItem> {
    let mut out = Vec::new();
    for (idx, item) in raw.into_iter().take(3).enumerate() {
        let q = item.question.trim().to_string();
        if q.is_empty() {
            continue;
        }
        let mut opts: Vec<String> = Vec::new();
        for opt in item.options {
            let trimmed = opt.trim().to_string();
            if !trimmed.is_empty() && !opts.contains(&trimmed) && opts.len() < 4 {
                opts.push(trimmed);
            }
        }
        if opts.len() < 2 {
            continue;
        }
        let rec_idx = item.recommended.min(opts.len() - 1);
        let selected = opts[rec_idx].clone();
        let id = if item.id.trim().is_empty() {
            format!("q{}", idx + 1)
        } else {
            item.id.trim().to_string()
        };
        out.push(PlanClarificationItem {
            id,
            question: q,
            options: opts,
            selected,
            custom_note: String::new(),
        });
    }
    out
}

#[derive(Debug, Deserialize)]
pub(crate) struct LlmPlannedTask {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) key: String,
    #[serde(
        default,
        alias = "projectId",
        deserialize_with = "deserialize_null_default"
    )]
    pub(crate) project_id: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) domain: String,
    #[serde(
        default,
        alias = "agentId",
        deserialize_with = "deserialize_null_default"
    )]
    pub(crate) agent_id: String,
    #[serde(default = "default_true")]
    pub(crate) selected: bool,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) reason: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) title: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) description: String,
    #[serde(
        default,
        alias = "acceptanceCriteria",
        deserialize_with = "deserialize_null_default"
    )]
    pub(crate) acceptance_criteria: String,
    #[serde(
        default,
        alias = "dependsOn",
        deserialize_with = "deserialize_null_default"
    )]
    pub(crate) depends_on: Vec<String>,
}

/// 无工具单轮辅助调用（主控拆单 / 接口契约 / 返工影响评估 / 独立验收 / 会诊汇总 / 同伴答疑）的最小输出预算。
/// 推理模型（如 Gemini 4 / Claude Thinking / o-series）会把思维链 token 计入 `max_tokens` 总输出预算：
/// 若硬锁 4096，模型长思考未结束便触及输出上限，部分网关会直接断开分块流（`unexpected EOF during chunk size line`）
/// 或返回空正文。统一提升下限至 16384，并与模型自身声明的上限取交集。
pub(crate) const AUX_LLM_MIN_OUTPUT_TOKENS: u32 = 16_384;

/// 构造无工具辅助调用的 `ChatOptions`：保留充足输出预算以容纳推理模型的思维链，且不发送冗余 `tool_choice`。
pub(crate) fn build_aux_chat_options(
    base_chat_options: &ChatOptions,
    min_tokens: u32,
    effort: ReasoningEffort,
) -> ChatOptions {
    let base_max = base_chat_options.max_tokens.unwrap_or(min_tokens);
    let effective_max = base_max.max(min_tokens).min(32_768);
    ChatOptions {
        max_tokens: Some(effective_max),
        temperature: None,
        // 无工具请求保持 ToolChoice::Auto（wire 层省略 `tool_choice`），避免部分网关对无 `tools` 却带 `tool_choice: none` 异常断流。
        tool_choice: ToolChoice::Auto,
        reasoning_effort: Some(effort),
        ..base_chat_options.clone()
    }
}

/// 统一执行一次无工具流式辅助大模型调用，内置瞬断/可续写/可重试错误自动退避重连（对齐内核重试语义），
/// 并在日志中记录正文与思考片段长度，彻底避免网关偶发 `unexpected EOF` 直接打断主控评估或验收。
pub(crate) async fn stream_aux_completion_with_retry(
    provider: &Arc<dyn LlmProvider>,
    msgs: &[Message],
    options: &ChatOptions,
    timeout_secs: u64,
    max_attempts: u32,
    tag: &str,
) -> Result<String, String> {
    stream_aux_completion_with_retry_observed(
        provider,
        msgs,
        options,
        timeout_secs,
        max_attempts,
        tag,
        None,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn stream_aux_completion_with_retry_observed(
    provider: &Arc<dyn LlmProvider>,
    msgs: &[Message],
    options: &ChatOptions,
    timeout_secs: u64,
    max_attempts: u32,
    tag: &str,
    cancel: Option<&CancellationToken>,
    reporter: Option<&LeadAnalysisReporter>,
) -> Result<String, String> {
    let attempts = max_attempts.max(1);
    let mut last_err = String::new();
    for attempt in 1..=attempts {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err("已手动停止主控分析".to_string());
        }
        let fut = async {
            let mut stream = match provider.chat_stream(msgs, &[], options).await {
                Ok(s) => s,
                Err(e) => {
                    let retryable = e.retryable || e.resumable || e.http_status == Some(429);
                    return Err((
                        format!("模型请求失败: {e:?}"),
                        retryable,
                        e.retry_after_secs,
                    ));
                }
            };
            let mut raw = String::new();
            let mut reasoning_chars = 0usize;
            let mut stream_err: Option<zap_kernel::stream::ProviderError> = None;
            loop {
                let next_ev = if let Some(tok) = cancel {
                    tokio::select! {
                        _ = tok.cancelled() => {
                            return Err(("已手动停止主控分析".to_string(), false, None));
                        }
                        ev = stream.next() => ev,
                    }
                } else {
                    stream.next().await
                };
                let Some(ev) = next_ev else {
                    break;
                };
                match ev {
                    StreamEvent::TextDelta(d) => {
                        if let Some(rep) = reporter {
                            rep.on_host_event(HostChildTurnEvent::TextDelta(d.clone()));
                        }
                        raw.push_str(&d);
                    }
                    StreamEvent::Reasoning(r) => {
                        reasoning_chars += r.chars().count();
                        if let Some(rep) = reporter {
                            rep.on_host_event(HostChildTurnEvent::ReasoningDelta(r));
                        }
                    }
                    StreamEvent::Done { .. } => break,
                    StreamEvent::Error(e) => {
                        stream_err = Some(e);
                        break;
                    }
                    _ => {}
                }
            }
            if let Some(err) = stream_err {
                if raw.trim().is_empty() {
                    let retryable = err.resumable || err.retryable || err.http_status == Some(429);
                    let detail = if reasoning_chars > 0 {
                        format!("模型流式响应报错（已输出思维链 {reasoning_chars} 字但正文未开始即中断）: {err:?}")
                    } else {
                        format!("模型流式响应报错: {err:?}")
                    };
                    return Err((detail, retryable, err.retry_after_secs));
                }
                tracing::warn!(
                    "[zap-agent-teams] {tag} stream error after partial output (raw_len={}, reasoning_chars={reasoning_chars}): {err:?}",
                    raw.len()
                );
            }
            Ok::<String, (String, bool, Option<u64>)>(raw)
        };

        // 仅在显式给定 timeout_secs > 0 时启用单次超时；且单次长超时不再标记为 retryable=true，避免 180s × 3 无意义叠加空等。
        let attempt_res = if timeout_secs > 0 {
            match tokio::time::timeout(Duration::from_secs(timeout_secs), fut).await {
                Ok(res) => res,
                Err(_) => Err((
                    format!(
                        "主控模型评估超时（{timeout_secs} 秒内未完成响应），请稍后重试或切换主控模型"
                    ),
                    false,
                    None,
                )),
            }
        } else {
            fut.await
        };

        match attempt_res {
            Ok(text) => return Ok(text),
            Err((err_msg, retryable, retry_after)) => {
                last_err = err_msg;
                if !retryable
                    || attempt >= attempts
                    || cancel.is_some_and(CancellationToken::is_cancelled)
                {
                    return Err(last_err);
                }
                let backoff_secs = retry_after
                    .map(|s| s.clamp(1, 15))
                    .unwrap_or_else(|| (1u64 << (attempt - 1)).min(4));
                if let Some(rep) = reporter {
                    rep.push_log(
                        "structuring_json",
                        format!("遇到瞬时网络波动，{backoff_secs} 秒后自动重连（第 {attempt}/{attempts} 次）…"),
                    );
                }
                tracing::warn!(
                    "[zap-agent-teams] {tag} attempt {attempt}/{attempts} transient failure, retrying in {backoff_secs}s: {last_err}"
                );
                if let Some(tok) = cancel {
                    tokio::select! {
                        _ = tok.cancelled() => return Err("已手动停止主控分析".to_string()),
                        _ = tokio::time::sleep(Duration::from_secs(backoff_secs)) => {}
                    }
                } else {
                    tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
                }
            }
        }
    }
    Err(last_err)
}

pub(crate) fn build_user_message(text: &str, images: &[TeamImage]) -> Message {
    if images.is_empty() {
        Message::user(text)
    } else {
        let imgs = images
            .iter()
            .map(|i| ImageContent {
                media_type: i.media_type.clone(),
                data: i.data.clone(),
            })
            .collect();
        Message::user_with_images(text, imgs)
    }
}

fn resolve_lead_agent_id(override_id: Option<&str>, default_id: &str) -> String {
    if let Some(ov) = override_id.map(str::trim).filter(|s| !s.is_empty()) {
        return ov.to_string();
    }
    let def = default_id.trim();
    if def.is_empty() {
        "none".to_string()
    } else {
        def.to_string()
    }
}

fn strip_recall_tool_footer(text: &str) -> String {
    if let Some(idx) = text.find("[Memory Recall Tool]") {
        let prefix = text[..idx].trim_end();
        if text.trim_end().ends_with("</system-reminder>")
            && !prefix.ends_with("</system-reminder>")
        {
            format!("{prefix}\n</system-reminder>")
        } else {
            prefix.to_string()
        }
    } else {
        text.to_string()
    }
}

/// 当主控经理绑定了专属记忆智能体（非空且不为 `"none"`）时，读取其静态规则档案与按本次查询召回的相关神经记忆知识。
pub(crate) async fn build_lead_agent_memory_context(
    lead_agent_id: &str,
    query_text: &str,
) -> Option<String> {
    let aid = lead_agent_id.trim();
    if aid.is_empty() || aid == "none" {
        return None;
    }
    let aid_owned = aid.to_string();
    let query_owned = truncate_chars_safe(query_text, 1000);
    tokio::task::spawn_blocking(move || {
        let virtual_sid = format!("team_lead_memory_{aid_owned}");
        if zap_neural_memory::bind_session_neural_agent(&virtual_sid, &aid_owned).is_err() {
            return None;
        }
        let mut parts: Vec<String> = Vec::new();
        if let Some(static_blk) = zap_neural_memory::build_static_system_block(&virtual_sid) {
            let trimmed = static_blk.trim();
            if !trimmed.is_empty() {
                parts.push(trimmed.to_string());
            }
        }
        if !query_owned.trim().is_empty() {
            if let Some(dynamic_blk) = zap_neural_memory::build_dynamic_turn_reminder(
                &virtual_sid,
                &query_owned,
                Path::new(""),
            ) {
                let cleaned = strip_recall_tool_footer(dynamic_blk.trim());
                if !cleaned.trim().is_empty() {
                    parts.push(cleaned);
                }
            }
        }
        if parts.is_empty() {
            return None;
        }
        let body = truncate_chars_safe(&parts.join("\n\n"), 6000);
        Some(format!(
            "[Lead Manager Neural Memory Context]\n\
Apply the bound lead manager agent's persona, architectural rules, preferences, and recalled knowledge below when planning, designing unified contracts, or assessing revision impact.\n\
Note: tool calls are disabled in this planning request; rely directly on the injected context below.\n\n\
{body}"
        ))
    })
    .await
    .ok()
    .flatten()
}

fn build_lead_messages(
    lead_memory: Option<String>,
    prompt: &str,
    images: &[TeamImage],
) -> Vec<Message> {
    let user_msg = build_user_message(prompt, images);
    match lead_memory.filter(|s| !s.trim().is_empty()) {
        Some(sys) => vec![Message::system(sys), user_msg],
        None => vec![user_msg],
    }
}

/// 将 Zap 已配置的全部记忆智能体格式化为主控可读清单，确保主控能直接按需求精准勾选对应 `agent_id`。
fn format_available_agents_desc(agents: &[NeuralAgent]) -> String {
    if agents.is_empty() {
        return "(none)".to_string();
    }
    agents
        .iter()
        .map(|a| {
            let hint = a.hint.trim();
            if hint.is_empty() {
                format!("- agent_id: `{}` | name: `{}`", a.id, a.label)
            } else {
                format!(
                    "- agent_id: `{}` | name: `{}` | hint: {}",
                    a.id,
                    a.label,
                    truncate_chars_safe(hint, 140)
                )
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 跨全部关联项目目录同步提取仓库技术栈惯例与与本次需求关键词命中的真实源码片段，
/// 既可作为主控只读勘察的初始锚点，也能在兜底纯文本调用时保证具备真实关联代码上下文。
async fn collect_linked_projects_code_evidence(
    project_dirs: Vec<(String, String, String)>,
    query_text: String,
) -> String {
    tokio::task::spawn_blocking(move || {
        let mut blocks: Vec<String> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for (name, domain, raw_dir) in project_dirs {
            let clean_dir = clean_path_str(&raw_dir);
            if clean_dir.is_empty() || !seen.insert(clean_dir.to_ascii_lowercase()) {
                continue;
            }
            let p = Path::new(&clean_dir);
            if !p.is_dir() {
                continue;
            }
            let conv = inspect_repo_conventions(p);
            let evidence = if query_text.trim().is_empty() {
                String::new()
            } else {
                truncate_chars_safe(&scan_peer_repo_evidence(p, "", &query_text), 1600)
            };
            let title = if name.trim().is_empty() {
                p.file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| clean_dir.clone())
            } else {
                name.trim().to_string()
            };
            let mut sec = format!(
                "### [{}] {} (`{}`)\n{}",
                domain_badge_cn(&domain),
                title,
                clean_dir,
                conv
            );
            if !evidence.trim().is_empty() {
                sec.push_str(&format!("\nRelevant Code Hits:\n{evidence}"));
            }
            blocks.push(sec);
            if blocks.len() >= 6 {
                break;
            }
        }
        if blocks.is_empty() {
            "(no accessible local project directories)".to_string()
        } else {
            truncate_chars_safe(&blocks.join("\n\n"), 5600)
        }
    })
    .await
    .unwrap_or_else(|_| "(code evidence probe skipped)".to_string())
}

/// 以主控专属只读模式（`TeamToolAccessMode::LeadReadOnly`）派发一次真实代码勘察回合：
/// 主控可直接使用 `code_explore` / `grep` / `glob` / `read` / `memory_recall` 查阅全部关联项目目录源码，
/// 严禁修改任何文件、执行命令或嵌套调用 `team_ask_peer`。
/// - 若 `run_id` 对应已持久化的任务单，自动将本次主控会话 ID 写入 `team_runs.lead_session_id` 并保留会话供工作台随时查阅与跳转原生会话（若此前存在旧主控会话则同步清理）；
/// - 若 `run_id` 为空或未入库：当 `retain_unowned_session == true` 时成功完成后保留会话并返回其 `session_id` 交由新任务单承接；否则回合结束后自动清理临时分析会话。
/// `timeout_secs` 为 `None` 时不设硬墙钟超时（与正常会话/子智能体一致，依赖内核滑动静默超时、轮数上限与外部取消令牌）。
#[allow(clippy::too_many_arguments)]
async fn run_lead_readonly_inspection_turn(
    host: &Arc<dyn TeamHost>,
    run_id: &str,
    tag: &str,
    lead_model: &str,
    lead_agent_id: &str,
    project_dirs: &[(String, String, String)],
    fallback_working_dir: &Path,
    prompt: &str,
    images: &[TeamImage],
    timeout_secs: Option<u64>,
    ext_cancel: Option<&CancellationToken>,
    reporter: Option<&LeadAnalysisReporter>,
) -> Result<String, String> {
    run_lead_readonly_inspection_turn_with_retention(
        host,
        run_id,
        tag,
        lead_model,
        lead_agent_id,
        project_dirs,
        fallback_working_dir,
        prompt,
        images,
        timeout_secs,
        ext_cancel,
        reporter,
        false,
    )
    .await
    .map(|(text, _)| text)
}

#[allow(clippy::too_many_arguments)]
async fn run_lead_readonly_inspection_turn_with_retention(
    host: &Arc<dyn TeamHost>,
    run_id: &str,
    tag: &str,
    lead_model: &str,
    lead_agent_id: &str,
    project_dirs: &[(String, String, String)],
    fallback_working_dir: &Path,
    prompt: &str,
    images: &[TeamImage],
    timeout_secs: Option<u64>,
    ext_cancel: Option<&CancellationToken>,
    reporter: Option<&LeadAnalysisReporter>,
    retain_unowned_session: bool,
) -> Result<(String, String), String> {
    if ext_cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err("已手动停止主控分析".to_string());
    }
    let mut existing_dirs: Vec<(String, String, PathBuf)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (name, domain, raw_dir) in project_dirs {
        let clean = clean_path_str(raw_dir);
        if clean.is_empty() || !seen.insert(clean.to_ascii_lowercase()) {
            continue;
        }
        let pb = PathBuf::from(&clean);
        if pb.is_dir() {
            let label = if name.trim().is_empty() {
                pb.file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| clean.clone())
            } else {
                name.trim().to_string()
            };
            existing_dirs.push((label, domain.clone(), pb));
        }
    }
    if existing_dirs.is_empty() {
        return Err("no_existing_local_project_dir".to_string());
    }

    let primary_wd = existing_dirs
        .first()
        .map(|(_, _, p)| p.clone())
        .unwrap_or_else(|| fallback_working_dir.to_path_buf());
    let primary_hash = host.hash_path(&primary_wd);
    let sid = format!("team_lead_{}_{}", tag, uuid::Uuid::new_v4().simple());

    let dirs_list = existing_dirs
        .iter()
        .map(|(label, domain, p)| {
            format!(
                "- [{}] {}: `{}`",
                domain_badge_cn(domain),
                label,
                path_to_clean_str(p)
            )
        })
        .collect::<Vec<_>>()
        .join("\n");

    let extra_guard = format!(
        "TEAM LEAD READ-ONLY REQUIREMENT ANALYSIS & AGENT SELECTION:\n\
         - You are in STRICT READ-ONLY mode (`code_explore`, `grep`, `glob`, `read`, `memory_recall`). NEVER write, edit, create, or delete files, and NEVER run shell commands.\n\
         - Associated project directories you may inspect using absolute paths:\n{dirs_list}\n\
         - Batch independent read-only tool calls in parallel when inspecting multiple repos (typically 2~6 focused tool calls; do not over-explore unrelated modules).\n\
         - After inspecting, output ONLY the exact raw JSON object requested in the user prompt as your final reply (no extra prose around the final JSON)."
    );

    let aid_bind = lead_agent_id.trim().to_string();
    if !aid_bind.is_empty() && aid_bind != "none" {
        let sid_b = sid.clone();
        let _ = tokio::task::spawn_blocking(move || {
            zap_neural_memory::bind_session_neural_agent(&sid_b, &aid_bind)
        })
        .await;
    }

    // 若 run_id 对应真实任务单，先持久化 lead_session_id 让工作台在运行期与完成后均可随时查阅主控会话
    let mut persisted_on_run = false;
    let rid_clean = run_id.trim().to_string();
    if !rid_clean.is_empty() {
        let rid_db = rid_clean.clone();
        let sid_db = sid.clone();
        if let Ok(Ok((updated, replaced_prev))) = tokio::task::spawn_blocking(move || {
            with_team_store(|s| update_run_lead_session_conn(&s.conn, &rid_db, &sid_db))
        })
        .await
        {
            persisted_on_run = updated;
            if let Some(old_sid) = replaced_prev {
                let host_del = Arc::clone(host);
                tokio::spawn(async move {
                    let _ = host_del.delete_session(&old_sid, None).await;
                });
            }
        }
    }

    register_team_session_ctx(
        &sid,
        ActiveTeamSessionCtx {
            run_id: run_id.to_string(),
            task_id: String::new(),
            domain: "general".to_string(),
            actor_label: "主控需求分析".to_string(),
            provider_name: lead_model.trim().to_string(),
            access_mode: TeamToolAccessMode::LeadReadOnly,
        },
    );

    if let Some(rep) = reporter {
        rep.set_session_id(&sid);
        let dir_names = existing_dirs
            .iter()
            .map(|(label, _, _)| label.as_str())
            .collect::<Vec<_>>()
            .join("、");
        rep.set_phase(
            "inspecting_code",
            format!("主控正在以只读模式查阅关联项目源码（{dir_names}）…"),
        );
    }

    let cancel = match ext_cancel {
        Some(parent) => parent.child_token(),
        None => CancellationToken::new(),
    };

    struct ReadonlyLeadGuard {
        active: bool,
        persisted_on_run: bool,
        sid: String,
        primary_hash: String,
        cancel: CancellationToken,
        host: Arc<dyn TeamHost>,
    }

    impl Drop for ReadonlyLeadGuard {
        fn drop(&mut self) {
            if !self.active {
                return;
            }
            self.cancel.cancel();
            unregister_team_session_ctx(&self.sid);
            let host = Arc::clone(&self.host);
            let sid = self.sid.clone();
            let hash = self.primary_hash.clone();
            let should_delete = !self.persisted_on_run;
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                rt.spawn(async move {
                    let _ = host.stop_session(&sid, Duration::from_secs(5)).await;
                    if should_delete {
                        let _ = host.delete_session(&sid, Some(&hash)).await;
                    }
                });
            }
        }
    }

    let mut lead_guard = ReadonlyLeadGuard {
        active: true,
        persisted_on_run,
        sid: sid.clone(),
        primary_hash: primary_hash.clone(),
        cancel: cancel.clone(),
        host: Arc::clone(host),
    };

    let session_title = match tag {
        "plan" => "🐳 [主控需求拆单]".to_string(),
        "triage_plan" => "🐳 [主控会诊拆单]".to_string(),
        "rev_plan" => "🐳 [主控返工评估]".to_string(),
        "inc_plan" => "🐳 [主控新增成员评估]".to_string(),
        other => format!("🐳 [主控只读需求分析 · {other}]"),
    };

    let req = HostChildTurnRequest {
        message: prompt.to_string(),
        working_dir: primary_wd,
        provider: (!lead_model.trim().is_empty()).then(|| lead_model.trim().to_string()),
        session_id: sid.clone(),
        images: images
            .iter()
            .map(|i| (i.media_type.clone(), i.data.clone()))
            .collect(),
        extra_system_append: Some(extra_guard),
        session_title: Some(session_title),
    };

    let observer = reporter.map(LeadAnalysisReporter::as_host_observer);
    let turn_res = match timeout_secs {
        Some(secs) if secs > 0 => tokio::time::timeout(
            Duration::from_secs(secs),
            host.run_child_turn_observed(req, cancel.clone(), observer),
        )
        .await
        .map_err(|_| format!("主控只读勘察关联代码超时（{secs} 秒内未完成）")),
        _ => Ok(host
            .run_child_turn_observed(req, cancel.clone(), observer)
            .await),
    };
    if turn_res.is_err() || cancel.is_cancelled() {
        cancel.cancel();
        let _ = host.stop_session(&sid, Duration::from_secs(5)).await;
    }

    lead_guard.active = false;
    unregister_team_session_ctx(&sid);
    let turn_succeeded = matches!(turn_res, Ok(Ok((ref text, _))) if !text.trim().is_empty());
    let keep_session = persisted_on_run || (retain_unowned_session && turn_succeeded);
    if !keep_session {
        let _ = host.delete_session(&sid, Some(&primary_hash)).await;
    }

    match turn_res {
        Ok(Ok((text, _))) if !text.trim().is_empty() => Ok((text, sid)),
        Ok(Ok(_)) => Err("empty_readonly_turn_output".to_string()),
        Ok(Err(e)) => Err(e),
        Err(timeout_msg) => Err(timeout_msg),
    }
}

/// 从模型回复中提取所有可能的 JSON 对象候选（兼容 ```json 代码块、前后夹杂分析文字及平衡花括号扫描）。
fn extract_json_candidates(raw: &str) -> Vec<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let mut candidates: Vec<&str> = Vec::new();
    let mut search = trimmed;
    while let Some(open) = search.find("```") {
        let after_open = &search[open + 3..];
        let body_start = after_open.find('\n').map(|i| i + 1).unwrap_or(0);
        let body = &after_open[body_start..];
        if let Some(close) = body.find("```") {
            let block = body[..close].trim();
            if let Some(obj) = extract_json_object(block) {
                if !candidates.contains(&obj) {
                    candidates.push(obj);
                }
            }
            search = &body[close + 3..];
        } else {
            break;
        }
    }
    if let Some(obj) = extract_json_object(trimmed) {
        if !candidates.contains(&obj) {
            candidates.push(obj);
        }
    }
    let mut depth = 0usize;
    let mut in_str = false;
    let mut escaped = false;
    let mut start_idx: Option<usize> = None;
    for (idx, ch) in trimmed.char_indices() {
        if in_str {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        match ch {
            '"' => in_str = true,
            '{' => {
                if depth == 0 {
                    start_idx = Some(idx);
                }
                depth += 1;
            }
            '}' => {
                if depth > 0 {
                    depth -= 1;
                    if depth == 0 {
                        if let Some(st) = start_idx.take() {
                            let slice = &trimmed[st..=idx];
                            if !candidates.contains(&slice) {
                                candidates.push(slice);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    candidates
}

fn parse_json_from_text<T: for<'de> Deserialize<'de>>(raw: &str) -> Result<T, String> {
    if raw.trim().is_empty() {
        return Err("模型返回内容为空".to_string());
    }
    let candidates = extract_json_candidates(raw);
    let mut last_err = String::from("未在回复中找到有效的 JSON 对象");
    for cand in candidates {
        match serde_json::from_str::<T>(cand) {
            Ok(parsed) => return Ok(parsed),
            Err(e) => last_err = e.to_string(),
        }
    }
    Err(format!("JSON 解析失败: {last_err}"))
}

/// 立即创建 `pipeline` 模式的初始任务单（`stage = "planning"`, `status = "running"`），随后由后台异步跑阶段 1+2。
#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_arguments)]
pub async fn create_pending_pipeline_run(
    host: &dyn TeamHost,
    user_goal: &str,
    lead_model_override: Option<&str>,
    lead_agent_id_override: Option<&str>,
    sql_agent_id_override: Option<&str>,
    selected_projects: &[TeamProjectPreset],
    source_triage_id: Option<&str>,
    images: Vec<TeamImage>,
    prompt_overrides: BTreeMap<String, String>,
) -> Result<TeamRunDetail, String> {
    let goal = user_goal.trim();
    if goal.is_empty() && images.is_empty() {
        return Err("请输入需要拆解的任务需求或粘贴参考图".to_string());
    }
    let goal_text = if goal.is_empty() {
        "请根据附带的效果图/原型截图完成跨项目功能设计与开发。".to_string()
    } else {
        goal.to_string()
    };

    let (global_cfg, presets, custom_projects, agents) = tokio::task::spawn_blocking(|| {
        let (cfg, presets, custom_projects) = with_team_store(|s| {
            Ok((
                load_config_conn(&s.conn),
                load_role_presets_conn(&s.conn)?,
                load_custom_projects_conn(&s.conn)?,
            ))
        })?;
        let agents = zap_neural_memory::list_neural_agents().unwrap_or_default();
        Ok::<_, String>((cfg, presets, custom_projects, agents))
    })
    .await
    .map_err(|e| format!("加载任务配置失败: {e}"))??;

    let preset_map: HashMap<String, RoleBindingPreset> = presets
        .into_iter()
        .map(|p| (normalize_domain(&p.domain), p))
        .collect();

    let config = crate::host::load_config()?;
    let default_model = config.effective_model_selection().unwrap_or_default();
    let lead_model = lead_model_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            (!global_cfg.default_model.trim().is_empty())
                .then(|| global_cfg.default_model.trim().to_string())
        })
        .unwrap_or(default_model);

    let run_id = new_team_id("run");
    let now = now_ts();
    let run_title = default_run_title(&goal_text, "pipeline");

    let seed_source: &[TeamProjectPreset] = if !selected_projects.is_empty() {
        selected_projects
    } else {
        &custom_projects
    };

    // 如果用户指定了涉及目录或已有项目库，先生成占位任务列表以便侧栏/舞台立即可见（阶段 1 完成后会用 AI 拆单结果精准替换）
    let mut initial_tasks = Vec::new();
    for (idx, p) in seed_source.iter().enumerate() {
        let dom = normalize_domain(&p.domain);
        let av = if p.avatar_id.trim().is_empty() {
            default_avatar_for_domain(&dom).to_string()
        } else {
            p.avatar_id.clone()
        };
        let aid = resolve_agent_id_for_domain(&p.agent_id, &dom, &preset_map, &agents);
        let agent_label = agents
            .iter()
            .find(|a| a.id == aid)
            .map(|a| a.label.clone())
            .unwrap_or_default();
        initial_tasks.push(TeamTask {
            id: new_team_id("tsk"),
            run_id: run_id.clone(),
            domain: dom,
            title: format!("{} · 待生成分工", p.name),
            description: String::new(),
            acceptance_criteria: String::new(),
            depends_on: Vec::new(),
            wave: 1,
            sort_order: idx,
            project_slot_id: p.id.clone(),
            project_name: p.name.clone(),
            avatar_id: av,
            working_dir: p.working_dir.clone(),
            project_hash: if p.working_dir.trim().is_empty() {
                String::new()
            } else {
                host.hash_path(Path::new(p.working_dir.trim()))
            },
            agent_id: aid,
            agent_label,
            model: p.model.clone(),
            session_id: String::new(),
            custom_prompt: String::new(),
            images: Vec::new(),
            revision_note: String::new(),
            status: "pending".to_string(),
            attempt: 0,
            attempt_id: String::new(),
            repair_count: 0,
            contract_summary: String::new(),
            last_output_excerpt: String::new(),
            verify_verdict: String::new(),
            verify_feedback: String::new(),
            touched_files: Vec::new(),
            round_touched_files: Vec::new(),
            delivered_sql: String::new(),
            rework_sql: String::new(),
            round_duration_secs: 0,
            active_started_at: String::new(),
            started_at: String::new(),
            updated_at: now.clone(),
            finished_at: String::new(),
        });
    }

    let resolved_sql_agent = sql_agent_id_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            preset_map
                .get("sql")
                .map(|p| p.agent_id.clone())
                .filter(|s| !s.trim().is_empty() && s != "none")
        })
        .unwrap_or_else(|| "none".to_string());
    let resolved_sql_wd = selected_projects
        .iter()
        .find(|p| normalize_domain(&p.domain) == "sql")
        .or_else(|| {
            selected_projects
                .iter()
                .find(|p| normalize_domain(&p.domain) == "backend")
        })
        .or_else(|| selected_projects.first())
        .map(|p| clean_path_str(&p.working_dir))
        .unwrap_or_default();

    let run = TeamRun {
        id: run_id.clone(),
        title: run_title,
        user_goal: goal_text,
        mode: "pipeline".to_string(),
        status: "running".to_string(),
        stage: "planning".to_string(),
        requires_db: false,
        execution_plan: String::new(),
        clarifications: Vec::new(),
        sql_schema_draft: String::new(),
        interface_spec: String::new(),
        delivery_sql: String::new(),
        sql_working_dir: resolved_sql_wd,
        sql_agent_id: resolved_sql_agent,
        sql_model: String::new(),
        sql_session_id: String::new(),
        prompt_overrides,
        goal_images: images,
        bound_projects: merge_bound_projects(selected_projects, &initial_tasks),
        revision: 1,
        auto_verify: global_cfg.auto_verify,
        max_repairs: global_cfg.max_repairs,
        lead_model,
        lead_agent_id: resolve_lead_agent_id(
            lead_agent_id_override,
            &global_cfg.default_lead_agent_id,
        ),
        lead_session_id: String::new(),
        current_round_no: 1,
        source_triage_id: source_triage_id.unwrap_or("").to_string(),
        synthesis_report: String::new(),
        created_at: now.clone(),
        updated_at: now,
        finished_at: String::new(),
    };

    tokio::task::spawn_blocking(move || {
        with_team_store(|store| {
            create_run_with_tasks_conn(&mut store.conn, &run, &initial_tasks)?;
            let _ = append_event_conn(
                &store.conn,
                &run.id,
                "design_planning_started",
                "",
                "lead_planner",
                "已创建新任务，主控智能体正在制定整体《执行计划》…",
                "",
            );
            load_run_detail_conn(&store.conn, &run.id, 0)?
                .ok_or_else(|| "创建任务后读取失败".to_string())
        })
    })
    .await
    .map_err(|e| format!("保存新任务失败: {e}"))?
}

/// 为指定 `pipeline` 任务生成《执行计划》、判断是否需要数据库设计并拆解出各项目子任务。
pub(crate) async fn build_pipeline_plan_for_run(
    host: &std::sync::Arc<dyn TeamHost>,
    run: &TeamRun,
    current_working_dir: &Path,
    feedback: Option<&str>,
    cancel: Option<&CancellationToken>,
    reporter: Option<&LeadAnalysisReporter>,
) -> Result<
    (
        String,
        bool,
        String,
        Vec<PlanClarificationItem>,
        Vec<TeamTask>,
    ),
    String,
> {
    let host_clone = std::sync::Arc::clone(host);
    let rid_seed = run.id.clone();
    let (presets, custom_projects, seed_tasks, agents, projects, global_cfg) =
        tokio::task::spawn_blocking(move || {
            let (presets, custom_projects, seed_tasks, global_cfg) = with_team_store(|s| {
                Ok((
                    load_role_presets_conn(&s.conn)?,
                    load_custom_projects_conn(&s.conn)?,
                    load_tasks_for_run_conn(&s.conn, &rid_seed).unwrap_or_default(),
                    load_config_conn(&s.conn),
                ))
            })?;
            let agents = zap_neural_memory::list_neural_agents().unwrap_or_default();
            let projects = host_clone.list_projects();
            Ok::<_, String>((
                presets,
                custom_projects,
                seed_tasks,
                agents,
                projects,
                global_cfg,
            ))
        })
        .await
        .map_err(|e| format!("加载项目上下文失败: {e}"))??;

    // 合并本单新建时用户显式指定的项目目录与全局项目卡片库（本单指定目录优先）
    let mut effective_projects: Vec<TeamProjectPreset> = Vec::new();
    let mut seen_dirs: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (idx, t) in seed_tasks.iter().enumerate() {
        let wd = clean_path_str(&t.working_dir);
        if wd.is_empty() || !seen_dirs.insert(wd.to_ascii_lowercase()) {
            continue;
        }
        effective_projects.push(TeamProjectPreset {
            id: if t.project_slot_id.trim().is_empty() {
                format!("seed_{}", idx + 1)
            } else {
                t.project_slot_id.clone()
            },
            name: if t.project_name.trim().is_empty() {
                Path::new(&wd)
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| t.title.clone())
            } else {
                t.project_name.clone()
            },
            domain: normalize_domain(&t.domain),
            working_dir: wd,
            agent_id: t.agent_id.clone(),
            avatar_id: t.avatar_id.clone(),
            model: t.model.clone(),
            notes: "Selected for this run".to_string(),
            sort_order: idx,
            updated_at: String::new(),
        });
    }
    if effective_projects.is_empty() {
        effective_projects = custom_projects;
    }

    let config = crate::host::load_config()?;
    let confirmed_text = format_confirmed_clarifications(&run.clarifications);
    let base_goal = if confirmed_text.is_empty() {
        run.user_goal.clone()
    } else {
        format!("{}\n\n{}", run.user_goal, confirmed_text)
    };
    let goal_for_llm = match feedback.map(str::trim).filter(|s| !s.is_empty()) {
        Some(fb) => format!(
            "{}\n\n【用户补充修改意见】：\n{}\n\n【上一版执行计划】：\n{}",
            base_goal,
            fb,
            truncate_chars_safe(&run.execution_plan, 1500)
        ),
        None => base_goal,
    };

    let llm_plan_opt = call_planner_llm(
        host,
        &run.id,
        &config,
        &run.lead_model,
        &run.lead_agent_id,
        current_working_dir,
        &goal_for_llm,
        "pipeline",
        &effective_projects,
        &agents,
        &projects,
        &run.goal_images,
        &run.prompt_overrides,
        &global_cfg.prompt_templates,
        cancel,
        reporter,
        false,
    )
    .await
    .map(|(plan, _)| plan);
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err("已手动停止主控拆单".to_string());
    }
    let llm_plan = llm_plan_opt
        .unwrap_or_else(|| build_heuristic_plan(&run.user_goal, "pipeline", &effective_projects));

    let clarifications = normalize_llm_clarifications(llm_plan.clarifications);
    let title = if llm_plan.title.trim().is_empty() {
        run.title.clone()
    } else {
        truncate_chars_safe(llm_plan.title.trim(), 72)
    };
    let has_sql_planned = llm_plan
        .tasks
        .iter()
        .any(|t| normalize_domain(&t.domain) == "sql");
    let requires_db = llm_plan.requires_db
        || has_sql_planned
        || goal_implies_db(&run.user_goal)
        || effective_projects
            .iter()
            .any(|p| normalize_domain(&p.domain) == "sql");
    let execution_plan = if llm_plan.execution_plan.trim().is_empty() {
        format!(
            "### 执行计划\n- 需求目标：{}\n- 涉及项目数：{}\n- 是否涉及数据库表结构设计：{}",
            run.user_goal,
            llm_plan.tasks.len(),
            if requires_db { "是" } else { "否" }
        )
    } else {
        llm_plan.execution_plan.trim().to_string()
    };

    let raw_tasks = if llm_plan.tasks.is_empty() {
        build_heuristic_plan(&run.user_goal, "pipeline", &effective_projects).tasks
    } else {
        llm_plan.tasks
    };

    let mut tasks = materialize_planned_tasks(
        host.as_ref(),
        &run.id,
        &run.user_goal,
        "pipeline",
        &run.lead_model,
        current_working_dir,
        raw_tasks,
        &effective_projects,
        &presets,
        &agents,
        &projects,
        None,
    );
    if !run.sql_agent_id.trim().is_empty() && run.sql_agent_id != "none" {
        for t in &mut tasks {
            if normalize_domain(&t.domain) == "sql"
                && (t.agent_id.is_empty() || t.agent_id == "none")
            {
                t.agent_id = run.sql_agent_id.clone();
                t.agent_label = agents
                    .iter()
                    .find(|a| a.id == t.agent_id)
                    .map(|a| a.label.clone())
                    .unwrap_or_default();
                if t.working_dir.trim().is_empty() && !run.sql_working_dir.trim().is_empty() {
                    t.working_dir = run.sql_working_dir.clone();
                    t.project_hash = host.hash_path(Path::new(&t.working_dir));
                }
            }
        }
    }

    Ok((title, requires_db, execution_plan, clarifications, tasks))
}

/// 阶段 3：主控根据用户已拍板确认的《表结构方案》和《执行计划》，统一约定《前后端接口、字典与权限方案》。
pub async fn generate_unified_interface_spec(
    run: &TeamRun,
    tasks: &[TeamTask],
    current_working_dir: &Path,
) -> String {
    let task_summary = tasks
        .iter()
        .map(|t| {
            format!(
                "- [{}] {} (`{}`): {}",
                domain_badge_cn(&t.domain),
                if t.project_name.is_empty() {
                    &t.title
                } else {
                    &t.project_name
                },
                t.working_dir,
                truncate_chars_safe(&t.description, 220)
            )
        })
        .collect::<Vec<_>>()
        .join("\n");

    let tasks_dirs: Vec<String> = tasks
        .iter()
        .map(|t| clean_path_str(&t.working_dir))
        .collect();
    let repo_conv_blocks = tokio::task::spawn_blocking(move || {
        let mut blocks = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for wd in tasks_dirs {
            if !wd.is_empty() && seen.insert(wd.to_ascii_lowercase()) {
                let p = Path::new(&wd);
                if p.is_dir() {
                    blocks.push(inspect_repo_conventions(p));
                }
            }
        }
        blocks
    })
    .await
    .unwrap_or_default();
    let task_summary = if repo_conv_blocks.is_empty() {
        task_summary
    } else {
        format!(
            "{}\n\nObserved Repository Conventions (MUST match route style, wrappers & permissions):\n{}",
            task_summary,
            repo_conv_blocks.join("\n")
        )
    };

    let fallback_plan = if run.execution_plan.trim().is_empty() {
        "见任务描述".to_string()
    } else {
        truncate_chars_safe(&run.execution_plan, 600)
    };
    let fallback_sql = if run.sql_schema_draft.trim().is_empty() {
        "（无新增/改表）".to_string()
    } else {
        truncate_chars_safe(&extract_compact_sql_ddl(&run.sql_schema_draft), 1000)
    };
    let fallback = format!(
        "### 前后端统一接口与联调约定\n\n#### 1. 接口约定摘要\n{}\n\n#### 2. 表结构要点\n{}\n\n#### 3. 协作分工\n{}\n\n请后端与各端严格对齐 REST 路径、JSON 驼峰字段、字典码值与权限标识。",
        fallback_plan,
        fallback_sql,
        truncate_chars_safe(&task_summary, 900)
    );

    let Ok(config) = crate::host::load_config() else {
        return fallback;
    };
    let prov_opt = (!run.lead_model.trim().is_empty()).then_some(run.lead_model.trim());
    let mut rt = zap_coding::CodingRuntimeConfig::from_config(
        &config,
        current_working_dir,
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
        ReasoningEffort::Medium,
    );
    let factory = crate::host::coding_provider_factory();
    let sid = format!("team-contract-spec-{}", uuid::Uuid::new_v4());
    let Ok(Ok(provider)) =
        tokio::task::spawn_blocking(move || factory.build(&coding_cfg, Some(&sid))).await
    else {
        return fallback;
    };

    let sql_part = if run.sql_schema_draft.trim().is_empty() {
        "（本次任务不涉及数据库建表/改表）".to_string()
    } else {
        run.sql_schema_draft.clone()
    };

    let (global_templates, compact_prompts) = tokio::task::spawn_blocking(|| {
        with_team_store(|s| {
            let cfg = load_config_conn(&s.conn);
            Ok((cfg.prompt_templates, cfg.compact_prompts))
        })
    })
    .await
    .ok()
    .and_then(Result::ok)
    .unwrap_or_else(|| (BTreeMap::new(), true));
    let (template, _) = resolve_effective_template(
        TPL_LEAD_INTERFACE_SPEC,
        None,
        Some(&run.prompt_overrides),
        &global_templates,
    );
    let confirmed_decisions = format_confirmed_clarifications(&run.clarifications);
    let raw_goal = if confirmed_decisions.is_empty() {
        run.user_goal.clone()
    } else {
        format!("{}\n\n{}", run.user_goal, confirmed_decisions)
    };
    let (spec_goal, spec_plan, spec_sql) = if compact_prompts {
        (
            truncate_chars_safe(&raw_goal, 900),
            truncate_chars_safe(&run.execution_plan, 1800),
            if run.sql_schema_draft.trim().is_empty() {
                sql_part.clone()
            } else {
                truncate_chars_safe(&extract_compact_sql_ddl(&sql_part), 2200)
            },
        )
    } else {
        (raw_goal, run.execution_plan.clone(), sql_part)
    };
    let prompt = render_template_single_pass(
        &template,
        &[
            ("user_goal", &spec_goal),
            ("execution_plan", &spec_plan),
            ("sql_schema_draft", &spec_sql),
            ("task_summary", &task_summary),
        ],
    );

    let lead_memory = build_lead_agent_memory_context(
        &run.lead_agent_id,
        &format!("{} {}", run.title, truncate_chars_safe(&run.user_goal, 500)),
    )
    .await;
    let msgs = build_lead_messages(lead_memory, &prompt, &run.goal_images);
    match stream_aux_completion_with_retry(
        &provider,
        &msgs,
        &options,
        150,
        2,
        "generate_unified_interface_spec",
    )
    .await
    {
        Ok(spec) if !spec.trim().is_empty() => spec,
        Ok(_) => fallback,
        Err(e) => {
            tracing::warn!("[zap-agent-teams] generate_unified_interface_spec failed: {e}");
            fallback
        }
    }
}

fn goal_implies_db(goal: &str) -> bool {
    let low = goal.to_ascii_lowercase();
    low.contains("表")
        || low.contains("字段")
        || low.contains("数据库")
        || low.contains("sql")
        || low.contains("ddl")
        || low.contains("达梦")
        || low.contains("dm8")
        || low.contains("新增功能")
        || low.contains("管理功能")
        || low.contains("后台配置")
        || low.contains("模块")
        || low.contains("公告")
        || low.contains("审批")
        || low.contains("记录")
}

/// 根据用户输入的需求（或线上报错），用于 `triage` 模式同步拆解任务草稿并预填项目目录与记忆智能体。
#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_arguments)]
pub async fn plan_team_run(
    host: &std::sync::Arc<dyn TeamHost>,
    user_goal: &str,
    mode: &str,
    lead_model_override: Option<&str>,
    lead_agent_id_override: Option<&str>,
    current_working_dir: &Path,
    selected_projects: Option<&[TeamProjectPreset]>,
    source_triage_id: Option<&str>,
    inherited_bindings: Option<&HashMap<String, (String, String, String)>>,
    images: Vec<TeamImage>,
    prompt_overrides: BTreeMap<String, String>,
) -> Result<TeamRunDetail, String> {
    let goal = user_goal.trim();
    if goal.is_empty() && images.is_empty() {
        return Err("请输入需要拆解的任务目标或故障现象".to_string());
    }
    let goal_text = if goal.is_empty() {
        "请结合附带的截图进行跨库分析与定位。".to_string()
    } else {
        goal.to_string()
    };

    let norm_mode = if mode.trim().eq_ignore_ascii_case("triage") {
        "triage"
    } else {
        "pipeline"
    };

    let host_clone = std::sync::Arc::clone(host);
    let (global_cfg, presets, custom_projects, agents, projects) =
        tokio::task::spawn_blocking(move || {
            let (cfg, presets, custom_projects) = with_team_store(|s| {
                Ok((
                    load_config_conn(&s.conn),
                    load_role_presets_conn(&s.conn)?,
                    load_custom_projects_conn(&s.conn)?,
                ))
            })?;
            let agents = zap_neural_memory::list_neural_agents().unwrap_or_default();
            let projects = host_clone.list_projects();
            Ok::<_, String>((cfg, presets, custom_projects, agents, projects))
        })
        .await
        .map_err(|e| format!("加载规划上下文失败: {e}"))??;

    let config = crate::host::load_config()?;
    let default_model = config.effective_model_selection().unwrap_or_default();
    let lead_model = lead_model_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            (!global_cfg.default_model.trim().is_empty())
                .then(|| global_cfg.default_model.trim().to_string())
        })
        .unwrap_or(default_model);
    let lead_agent_id =
        resolve_lead_agent_id(lead_agent_id_override, &global_cfg.default_lead_agent_id);

    let effective_projects: Vec<TeamProjectPreset> = match selected_projects {
        Some(sel) if !sel.is_empty() => sel.to_vec(),
        _ => custom_projects,
    };

    let (llm_plan, triage_lead_sid) = match call_planner_llm(
        host,
        "",
        &config,
        &lead_model,
        &lead_agent_id,
        current_working_dir,
        &goal_text,
        norm_mode,
        &effective_projects,
        &agents,
        &projects,
        &images,
        &prompt_overrides,
        &global_cfg.prompt_templates,
        None,
        None,
        true,
    )
    .await
    {
        Some((plan, sid)) => (plan, sid.unwrap_or_default()),
        None => (
            build_heuristic_plan(&goal_text, norm_mode, &effective_projects),
            String::new(),
        ),
    };

    let run_id = new_team_id("run");
    let now = now_ts();
    let run_title = if llm_plan.title.trim().is_empty() {
        default_run_title(&goal_text, norm_mode)
    } else {
        truncate_chars_safe(llm_plan.title.trim(), 72)
    };

    let raw_tasks = if llm_plan.tasks.is_empty() {
        build_heuristic_plan(&goal_text, norm_mode, &effective_projects).tasks
    } else {
        llm_plan.tasks
    };

    let tasks = materialize_planned_tasks(
        host.as_ref(),
        &run_id,
        &goal_text,
        norm_mode,
        &lead_model,
        current_working_dir,
        raw_tasks,
        &effective_projects,
        &presets,
        &agents,
        &projects,
        inherited_bindings,
    );

    let clarifications = normalize_llm_clarifications(llm_plan.clarifications);
    let run = TeamRun {
        id: run_id.clone(),
        title: run_title,
        user_goal: goal_text,
        mode: norm_mode.to_string(),
        status: "draft".to_string(),
        stage: if norm_mode == "triage" {
            "triage".to_string()
        } else {
            "awaiting_approval".to_string()
        },
        requires_db: llm_plan.requires_db,
        execution_plan: llm_plan.execution_plan,
        clarifications,
        sql_schema_draft: String::new(),
        interface_spec: String::new(),
        delivery_sql: String::new(),
        sql_working_dir: String::new(),
        sql_agent_id: "none".to_string(),
        sql_model: String::new(),
        sql_session_id: String::new(),
        prompt_overrides,
        goal_images: images,
        bound_projects: merge_bound_projects(&effective_projects, &tasks),
        revision: 1,
        auto_verify: global_cfg.auto_verify && norm_mode == "pipeline",
        max_repairs: if norm_mode == "pipeline" {
            global_cfg.max_repairs
        } else {
            0
        },
        lead_model,
        lead_agent_id,
        lead_session_id: triage_lead_sid,
        current_round_no: 1,
        source_triage_id: source_triage_id.unwrap_or("").to_string(),
        synthesis_report: String::new(),
        created_at: now.clone(),
        updated_at: now,
        finished_at: String::new(),
    };

    let detail = tokio::task::spawn_blocking(move || {
        with_team_store(|store| {
            create_run_with_tasks_conn(&mut store.conn, &run, &tasks)?;
            let mode_text = if run.mode == "triage" {
                "跨库联合排障会诊任务"
            } else {
                "跨项目研发任务"
            };
            let _ = append_event_conn(
                &store.conn,
                &run.id,
                "run_planned",
                "",
                "lead_planner",
                &format!(
                    "已生成{}（共 {} 个项目分工），请核对项目目录与专属智能体后启动执行。",
                    mode_text,
                    tasks.len()
                ),
                "",
            );
            load_run_detail_conn(&store.conn, &run.id, 0)?
                .ok_or_else(|| "创建任务后读取失败".to_string())
        })
    })
    .await
    .map_err(|e| format!("保存任务草稿失败: {e}"))??;

    Ok(detail)
}

/// 将规划阶段声明的 `depends_on` 引用（可为任务 `key`、`project_id`、`project_name` 或规范领域名）
/// 解析为目标 ID 列表，自动剔除自依赖与重复项。
fn resolve_planned_dep_refs(
    raw_deps: &[String],
    self_id: &str,
    ref_to_id: &HashMap<String, String>,
    domain_to_ids: &HashMap<String, Vec<String>>,
) -> Vec<String> {
    let mut resolved = Vec::new();
    let mut seen = HashSet::new();
    for raw in raw_deps {
        let k = raw.trim().to_ascii_lowercase();
        if k.is_empty() {
            continue;
        }
        if let Some(mapped) = ref_to_id.get(&k) {
            if mapped != self_id && seen.insert(mapped.clone()) {
                resolved.push(mapped.clone());
            }
            continue;
        }
        if matches!(
            k.as_str(),
            "sql" | "backend" | "frontend" | "mobile" | "qa" | "general"
        ) {
            if let Some(ids) = domain_to_ids.get(&k) {
                for mapped in ids {
                    if mapped != self_id && seen.insert(mapped.clone()) {
                        resolved.push(mapped.clone());
                    }
                }
            }
        }
    }
    resolved
}

/// 基于 `NewRunAnalyzedAgent.depends_on` 计算拓扑分层 `wave_order`（Kahn 分层，与 `compute_and_assign_waves` 保持一致）。
/// 未勾选成员恒为 `wave_order = 0`；若检测到环路，则清空环上依赖并回退至第 1 批。
fn assign_analyzed_agent_waves(entries: &mut [NewRunAnalyzedAgent]) {
    let selected_keys: HashSet<String> = entries
        .iter()
        .filter(|e| e.selected)
        .map(|e| e.key.clone())
        .collect();
    let order_index: HashMap<String, usize> = entries
        .iter()
        .enumerate()
        .map(|(i, e)| (e.key.clone(), i))
        .collect();

    let mut indegree: HashMap<String, usize> = HashMap::new();
    let mut dependents: HashMap<String, Vec<String>> = HashMap::new();

    for e in entries.iter_mut() {
        if !e.selected {
            e.depends_on.clear();
            e.wave_order = 0;
            continue;
        }
        let mut seen = HashSet::new();
        e.depends_on
            .retain(|d| d != &e.key && selected_keys.contains(d) && seen.insert(d.clone()));
        indegree.insert(e.key.clone(), e.depends_on.len());
        for dep in &e.depends_on {
            dependents
                .entry(dep.clone())
                .or_default()
                .push(e.key.clone());
        }
    }

    let mut queue: VecDeque<String> = VecDeque::new();
    let mut wave_by_key: HashMap<String, usize> = HashMap::new();
    let mut roots: Vec<String> = indegree
        .iter()
        .filter_map(|(k, &deg)| (deg == 0).then(|| k.clone()))
        .collect();
    roots.sort_by_key(|k| order_index.get(k).copied().unwrap_or(usize::MAX));
    for r in roots {
        wave_by_key.insert(r.clone(), 1);
        queue.push_back(r);
    }

    let mut visited = 0usize;
    while let Some(cur) = queue.pop_front() {
        visited += 1;
        let cur_wave = wave_by_key.get(&cur).copied().unwrap_or(1);
        if let Some(children) = dependents.get(&cur) {
            let mut sorted_children = children.clone();
            sorted_children.sort_by_key(|k| order_index.get(k).copied().unwrap_or(usize::MAX));
            for child in sorted_children {
                let next_wave = wave_by_key
                    .get(&child)
                    .copied()
                    .unwrap_or(1)
                    .max(cur_wave + 1);
                wave_by_key.insert(child.clone(), next_wave);
                if let Some(deg) = indegree.get_mut(&child) {
                    *deg = deg.saturating_sub(1);
                    if *deg == 0 {
                        queue.push_back(child);
                    }
                }
            }
        }
    }

    if visited != selected_keys.len() {
        for e in entries.iter_mut() {
            if e.selected {
                e.depends_on.clear();
                e.wave_order = 1;
            }
        }
        return;
    }

    for e in entries.iter_mut() {
        if e.selected {
            e.wave_order = wave_by_key.get(&e.key).copied().unwrap_or(1);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn materialize_planned_tasks(
    host: &dyn TeamHost,
    run_id: &str,
    goal: &str,
    norm_mode: &str,
    lead_model: &str,
    current_working_dir: &Path,
    raw_tasks: Vec<LlmPlannedTask>,
    custom_projects: &[TeamProjectPreset],
    presets: &[RoleBindingPreset],
    agents: &[NeuralAgent],
    projects: &[HostProjectInfo],
    inherited_bindings: Option<&HashMap<String, (String, String, String)>>,
) -> Vec<TeamTask> {
    let now = now_ts();
    let preset_map: HashMap<String, RoleBindingPreset> = presets
        .iter()
        .cloned()
        .map(|p| (normalize_domain(&p.domain), p))
        .collect();

    // 优先仅保留主控明确勾选（selected=true）的受影响任务；若全为 false 则保留原列表避免空编队
    let has_any_selected = raw_tasks.iter().any(|t| t.selected);
    let filtered_tasks: Vec<LlmPlannedTask> = if has_any_selected {
        raw_tasks.into_iter().filter(|t| t.selected).collect()
    } else {
        raw_tasks
    };

    // 第一遍：分配真实任务 ID 并建立 key/project/domain -> task_id 映射
    let mut ref_to_id: HashMap<String, String> = HashMap::new();
    let mut domain_to_ids: HashMap<String, Vec<String>> = HashMap::new();
    let mut sql_ids: Vec<String> = Vec::new();
    let mut non_qa_ids: Vec<String> = Vec::new();
    let mut allocated: Vec<(String, String, LlmPlannedTask)> =
        Vec::with_capacity(filtered_tasks.len());

    for (idx, item) in filtered_tasks.into_iter().take(8).enumerate() {
        let tid = new_team_id("tsk");
        let matched_custom = match_custom_project(&item.project_id, &item.domain, custom_projects);
        let dom = matched_custom
            .map(|p| normalize_domain(&p.domain))
            .unwrap_or_else(|| normalize_domain(&item.domain));
        let key = if item.key.trim().is_empty() {
            format!("step_{}", idx + 1)
        } else {
            item.key.trim().to_string()
        };
        ref_to_id.insert(key.to_ascii_lowercase(), tid.clone());
        if !item.project_id.trim().is_empty() {
            ref_to_id
                .entry(item.project_id.trim().to_ascii_lowercase())
                .or_insert_with(|| tid.clone());
        }
        if let Some(cp) = matched_custom {
            if !cp.id.trim().is_empty() {
                ref_to_id
                    .entry(cp.id.trim().to_ascii_lowercase())
                    .or_insert_with(|| tid.clone());
            }
            if !cp.name.trim().is_empty() {
                ref_to_id
                    .entry(cp.name.trim().to_ascii_lowercase())
                    .or_insert_with(|| tid.clone());
            }
        }
        domain_to_ids
            .entry(dom.clone())
            .or_default()
            .push(tid.clone());
        if dom == "sql" {
            sql_ids.push(tid.clone());
        }
        if dom != "qa" {
            non_qa_ids.push(tid.clone());
        }
        allocated.push((tid, dom, item));
    }

    let mut tasks: Vec<TeamTask> = Vec::with_capacity(allocated.len());
    let fallback_wd = path_to_clean_str(current_working_dir);

    for (idx, (tid, dom, item)) in allocated.into_iter().enumerate() {
        let matched_custom = match_custom_project(&item.project_id, &item.domain, custom_projects);
        let deps: Vec<String> = if norm_mode == "triage" || dom == "sql" {
            Vec::new()
        } else {
            // 尊重主控规划显式声明的跨任务依赖（例如总装/汇总、测试或 SQL 下游依赖），
            // 仅在未显式声明依赖时按角色约定补充兜底（QA 等非 QA、存在 SQL 成员时等 SQL）。
            let mut explicit =
                resolve_planned_dep_refs(&item.depends_on, &tid, &ref_to_id, &domain_to_ids);
            if explicit.is_empty() {
                if dom == "qa" {
                    explicit = non_qa_ids
                        .iter()
                        .filter(|id| id.as_str() != tid)
                        .cloned()
                        .collect();
                } else if !sql_ids.is_empty() {
                    explicit = sql_ids
                        .iter()
                        .filter(|id| id.as_str() != tid)
                        .cloned()
                        .collect();
                }
            }
            explicit
        };

        let llm_chosen_agent = item.agent_id.trim();
        let (wd, aid, task_model, slot_id, proj_name, avatar_id) = if let Some(cp) = matched_custom
        {
            let chosen_wd = if cp.working_dir.trim().is_empty() {
                fallback_wd.clone()
            } else {
                cp.working_dir.trim().to_string()
            };
            let explicit_aid = if !llm_chosen_agent.is_empty()
                && llm_chosen_agent != "none"
                && agents.iter().any(|a| a.id == llm_chosen_agent)
            {
                llm_chosen_agent
            } else {
                cp.agent_id.as_str()
            };
            let chosen_aid = resolve_agent_id_for_domain(explicit_aid, &dom, &preset_map, agents);
            let chosen_mdl = if cp.model.trim().is_empty() {
                lead_model.to_string()
            } else {
                cp.model.trim().to_string()
            };
            let chosen_avatar = if cp.avatar_id.trim().is_empty() {
                default_avatar_for_domain(&dom).to_string()
            } else {
                cp.avatar_id.clone()
            };
            (
                chosen_wd,
                chosen_aid,
                chosen_mdl,
                cp.id.clone(),
                cp.name.clone(),
                chosen_avatar,
            )
        } else {
            let (wd, fallback_aid, task_model) = resolve_role_binding(
                &dom,
                goal,
                &fallback_wd,
                lead_model,
                &preset_map,
                inherited_bindings,
                agents,
                projects,
            );
            let aid = if !llm_chosen_agent.is_empty()
                && llm_chosen_agent != "none"
                && agents.iter().any(|a| a.id == llm_chosen_agent)
            {
                llm_chosen_agent.to_string()
            } else {
                fallback_aid
            };
            (
                wd,
                aid,
                task_model,
                String::new(),
                String::new(),
                default_avatar_for_domain(&dom).to_string(),
            )
        };

        let agent_label = agents
            .iter()
            .find(|a| a.id == aid)
            .map(|a| a.label.clone())
            .unwrap_or_default();
        let proj_hash = if wd.trim().is_empty() {
            String::new()
        } else {
            host.hash_path(Path::new(&wd))
        };

        let title = if item.title.trim().is_empty() {
            if !proj_name.is_empty() {
                format!("{} 智能体", proj_name)
            } else {
                format!("{} 智能体", domain_badge_cn(&dom))
            }
        } else {
            item.title.trim().to_string()
        };

        let acceptance = if item.acceptance_criteria.trim().is_empty() {
            default_acceptance_for_domain(&dom, norm_mode)
        } else {
            item.acceptance_criteria.trim().to_string()
        };

        tasks.push(TeamTask {
            id: tid,
            run_id: run_id.to_string(),
            domain: dom,
            title,
            description: item.description.trim().to_string(),
            acceptance_criteria: acceptance,
            depends_on: deps,
            wave: 1,
            sort_order: idx,
            project_slot_id: slot_id,
            project_name: proj_name,
            avatar_id,
            working_dir: wd,
            project_hash: proj_hash,
            agent_id: aid,
            agent_label,
            model: task_model,
            session_id: String::new(),
            custom_prompt: String::new(),
            images: Vec::new(),
            revision_note: String::new(),
            status: "pending".to_string(),
            attempt: 0,
            attempt_id: String::new(),
            repair_count: 0,
            contract_summary: String::new(),
            last_output_excerpt: String::new(),
            verify_verdict: String::new(),
            verify_feedback: String::new(),
            touched_files: Vec::new(),
            round_touched_files: Vec::new(),
            delivered_sql: String::new(),
            rework_sql: String::new(),
            round_duration_secs: 0,
            active_started_at: String::new(),
            started_at: String::new(),
            updated_at: now.clone(),
            finished_at: String::new(),
        });
    }

    if compute_and_assign_waves(&mut tasks).is_err() {
        for t in &mut tasks {
            t.depends_on.clear();
        }
        let _ = compute_and_assign_waves(&mut tasks);
    }
    tasks
}

/// 将已完成的「三方跨库联合排障会诊任务」一键转化为「跨项目修复任务」，保留原参考图并进入四阶段设计。
pub async fn convert_triage_to_pipeline(
    host: &dyn TeamHost,
    triage_run_id: &str,
) -> Result<TeamRunDetail, String> {
    let tid = triage_run_id.trim().to_string();
    let triage_detail = tokio::task::spawn_blocking(move || {
        with_team_store(|store| load_run_detail_conn(&store.conn, &tid, 0))
    })
    .await
    .map_err(|e| e.to_string())??
    .ok_or_else(|| "未找到对应的排障会诊任务".to_string())?;

    let combined_goal = if triage_detail.run.synthesis_report.trim().is_empty() {
        format!("根据排障需求修复问题：\n{}", triage_detail.run.user_goal)
    } else {
        format!(
            "请基于以下跨库联合会诊根因结论落地修复方案：\n\n【原始问题】：\n{}\n\n【联合会诊结论与修复建议】：\n{}",
            triage_detail.run.user_goal,
            truncate_chars_safe(&triage_detail.run.synthesis_report, 3000)
        )
    };

    let triage_projects =
        merge_bound_projects(&triage_detail.run.bound_projects, &triage_detail.tasks);

    create_pending_pipeline_run(
        host,
        &combined_goal,
        Some(&triage_detail.run.lead_model),
        Some(&triage_detail.run.lead_agent_id),
        Some(&triage_detail.run.sql_agent_id),
        &triage_projects,
        Some(&triage_detail.run.id),
        triage_detail.run.goal_images,
        triage_detail.run.prompt_overrides,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
fn resolve_role_binding(
    domain: &str,
    goal: &str,
    fallback_wd: &str,
    lead_model: &str,
    presets: &HashMap<String, RoleBindingPreset>,
    inherited: Option<&HashMap<String, (String, String, String)>>,
    agents: &[NeuralAgent],
    projects: &[HostProjectInfo],
) -> (String, String, String) {
    if let Some(map) = inherited {
        if let Some((wd, aid, mdl)) = map.get(domain) {
            if !wd.is_empty() || aid != "none" {
                return (
                    if wd.is_empty() {
                        fallback_wd.to_string()
                    } else {
                        wd.clone()
                    },
                    aid.clone(),
                    if mdl.is_empty() {
                        lead_model.to_string()
                    } else {
                        mdl.clone()
                    },
                );
            }
        }
    }

    let preset = presets.get(domain);
    let wd = preset
        .map(|p| p.working_dir.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| guess_project_for_domain(domain, goal, projects))
        .unwrap_or_else(|| fallback_wd.to_string());

    let aid = resolve_agent_id_for_domain(
        preset.map(|p| p.agent_id.as_str()).unwrap_or(""),
        domain,
        presets,
        agents,
    );

    let mdl = preset
        .map(|p| p.model.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| lead_model.to_string());

    (wd, aid, mdl)
}

fn resolve_agent_id_for_domain(
    explicit_agent_id: &str,
    domain: &str,
    presets: &HashMap<String, RoleBindingPreset>,
    agents: &[NeuralAgent],
) -> String {
    let explicit = explicit_agent_id.trim();
    if !explicit.is_empty() && explicit != "none" && agents.iter().any(|a| a.id == explicit) {
        return explicit.to_string();
    }
    presets
        .get(domain)
        .map(|p| p.agent_id.trim().to_string())
        .filter(|s| !s.is_empty() && s != "none" && agents.iter().any(|a| a.id == *s))
        .or_else(|| guess_agent_for_domain(domain, agents))
        .unwrap_or_else(|| "none".to_string())
}

fn guess_agent_for_domain(domain: &str, agents: &[NeuralAgent]) -> Option<String> {
    let patterns: &[&str] = match domain {
        "sql" => &["sql", "db", "data", "mysql", "postgres", "数据库", "数仓"],
        "backend" => &[
            "backend", "server", "api", "rust", "java", "go", "后端", "服务",
        ],
        "frontend" => &["frontend", "web", "ui", "vue", "react", "前端", "界面"],
        "mobile" => &[
            "mobile",
            "app",
            "android",
            "ios",
            "flutter",
            "uniapp",
            "react-native",
            "移动",
            "小程序",
            "frontend",
            "前端",
        ],
        "qa" => &["qa", "test", "verify", "review", "测试", "验收"],
        _ => &["general", "default", "arch", "lead", "通用", "架构"],
    };
    for pat in patterns {
        if let Some(found) = agents.iter().find(|a| {
            a.id.to_ascii_lowercase().contains(pat)
                || a.name.to_ascii_lowercase().contains(pat)
                || a.label.to_ascii_lowercase().contains(pat)
        }) {
            return Some(found.id.clone());
        }
    }
    None
}

fn guess_project_for_domain(
    domain: &str,
    goal: &str,
    projects: &[HostProjectInfo],
) -> Option<String> {
    let goal_low = goal.to_ascii_lowercase();
    // 若用户原话点名了某个已知仓库名且与领域沾边，优先命中
    let patterns: &[&str] = match domain {
        "sql" => &[
            "sql",
            "db",
            "schema",
            "migration",
            "data",
            "server",
            "backend",
        ],
        "backend" => &["server", "backend", "api", "service", "core", "daemon"],
        "frontend" => &["web", "front", "ui", "admin", "client", "app", "portal"],
        _ => &[],
    };
    for p in projects {
        let name_low = p.name.to_ascii_lowercase();
        if !name_low.is_empty()
            && goal_low.contains(&name_low)
            && patterns.iter().any(|k| name_low.contains(k))
        {
            return Some(p.working_dir.to_string_lossy().replace('\\', "/"));
        }
    }
    for pat in patterns {
        if let Some(p) = projects
            .iter()
            .find(|p| p.name.to_ascii_lowercase().contains(pat))
        {
            return Some(p.working_dir.to_string_lossy().replace('\\', "/"));
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
async fn call_planner_llm(
    host: &Arc<dyn TeamHost>,
    run_id: &str,
    config: &zap_config::Config,
    lead_model: &str,
    lead_agent_id: &str,
    working_dir: &Path,
    goal: &str,
    mode: &str,
    custom_projects: &[TeamProjectPreset],
    agents: &[NeuralAgent],
    projects: &[HostProjectInfo],
    images: &[TeamImage],
    run_overrides: &BTreeMap<String, String>,
    global_templates: &BTreeMap<String, String>,
    cancel: Option<&CancellationToken>,
    reporter: Option<&LeadAnalysisReporter>,
    retain_unowned_session: bool,
) -> Option<(LlmPlanOutput, Option<String>)> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return None;
    }
    if let Some(rep) = reporter {
        if !lead_model.trim().is_empty() {
            rep.set_model(lead_model);
        }
        rep.set_phase("scanning_repos", "正在快速扫描关联项目目录结构与代码锚点…");
    }
    let custom_projects_owned: Vec<TeamProjectPreset> = custom_projects.to_vec();
    let wd_for_probe = working_dir.to_path_buf();
    let goal_for_probe = goal.to_string();
    let user_projects_desc = tokio::task::spawn_blocking(move || {
        if custom_projects_owned.is_empty() {
            if wd_for_probe.is_dir() {
                let conv = inspect_repo_conventions(&wd_for_probe);
                let hits = truncate_chars_safe(
                    &scan_peer_repo_evidence(&wd_for_probe, "", &goal_for_probe),
                    1400,
                );
                format!(
                    "(none configured yet)\nCurrent Dir Conventions:\n{conv}\nRelevant Code Hits:\n{hits}"
                )
            } else {
                "(none configured yet)".to_string()
            }
        } else {
            custom_projects_owned
                .iter()
                .map(|p| {
                    let conv = if !p.working_dir.trim().is_empty()
                        && Path::new(p.working_dir.trim()).is_dir()
                    {
                        let p_dir = Path::new(p.working_dir.trim());
                        let c = inspect_repo_conventions(p_dir).replace('\n', "\n  ");
                        let h = truncate_chars_safe(
                            &scan_peer_repo_evidence(p_dir, "", &goal_for_probe),
                            1100,
                        )
                        .replace('\n', "\n  ");
                        format!("\n  {c}\n  Relevant Code Hits:\n  {h}")
                    } else {
                        String::new()
                    };
                    format!(
                        "- project_id: `{}` | name: `{}` | role_tag: `{}` | dir: `{}` | notes: {}{}",
                        p.id,
                        p.name,
                        p.domain,
                        p.working_dir,
                        if p.notes.trim().is_empty() {
                            "-"
                        } else {
                            p.notes.trim()
                        },
                        conv
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        }
    })
    .await
    .unwrap_or_else(|_| "(none configured yet)".to_string());

    let available_agents_desc = format_available_agents_desc(agents);

    let known_repos = if projects.is_empty() {
        "(none)".to_string()
    } else {
        let configured_dirs: std::collections::HashSet<String> = custom_projects
            .iter()
            .map(|p| p.working_dir.trim().to_ascii_lowercase())
            .collect();
        let limit = if custom_projects.is_empty() { 10 } else { 5 };
        let items: Vec<String> = projects
            .iter()
            .filter(|p| {
                !configured_dirs.contains(&path_to_clean_str(&p.working_dir).to_ascii_lowercase())
            })
            .take(limit)
            .map(|p| format!("- {} ({})", p.name, path_to_clean_str(&p.working_dir)))
            .collect();
        if items.is_empty() {
            "(covered by Projects)".to_string()
        } else {
            items.join("\n")
        }
    };

    let template_id = if mode == "triage" {
        TPL_LEAD_PLANNER_TRIAGE
    } else {
        TPL_LEAD_PLANNER_PIPELINE
    };
    let (template, _) =
        resolve_effective_template(template_id, None, Some(run_overrides), global_templates);
    let wd = path_to_clean_str(working_dir);
    let mut prompt = render_template_single_pass(
        &template,
        &[
            ("user_goal", goal),
            ("user_projects", &user_projects_desc),
            ("available_agents", &available_agents_desc),
            ("known_repos", &known_repos),
            ("current_working_dir", &wd),
        ],
    );
    // 若用户自定义模板未包含 {{available_agents}} 占位符，追加可用智能体清单供主控精准选型
    if !template.contains("{{available_agents}}") && !agents.is_empty() {
        prompt.push_str(&format!(
            "\n\nAvailable Agents (pick best matching `agent_id` for each selected task):\n{available_agents_desc}"
        ));
    }

    // 优先通过严格只读工具会话查阅关联项目真实代码再产出需求分析与智能体勾选
    let mut inspect_dirs: Vec<(String, String, String)> = custom_projects
        .iter()
        .filter(|p| !p.working_dir.trim().is_empty())
        .map(|p| (p.name.clone(), p.domain.clone(), p.working_dir.clone()))
        .collect();
    if inspect_dirs.is_empty() && working_dir.is_dir() {
        inspect_dirs.push((
            working_dir
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "workspace".to_string()),
            "general".to_string(),
            path_to_clean_str(working_dir),
        ));
    }

    let mut readonly_prose_findings: Option<String> = None;
    let mut observed_lead_sid: Option<String> = None;
    if !inspect_dirs.is_empty() {
        match run_lead_readonly_inspection_turn_with_retention(
            host,
            run_id,
            if mode == "triage" {
                "triage_plan"
            } else {
                "plan"
            },
            lead_model,
            lead_agent_id,
            &inspect_dirs,
            working_dir,
            &prompt,
            images,
            None,
            cancel,
            reporter,
            retain_unowned_session,
        )
        .await
        {
            Ok((raw_ro, sid)) => {
                observed_lead_sid = Some(sid);
                if let Ok(parsed) = parse_json_from_text::<LlmPlanOutput>(&raw_ro) {
                    return Some((parsed, observed_lead_sid));
                }
                if let Some(rep) = reporter {
                    rep.set_phase(
                        "structuring_json",
                        "源码勘察已完成，正在整理标准结构化分析结论与智能体勾选…",
                    );
                }
                tracing::info!(
                    "[zap-agent-teams] call_planner_llm read-only turn returned prose (len={}), extracting JSON",
                    raw_ro.len()
                );
                readonly_prose_findings = Some(truncate_chars_safe(&raw_ro, 5000));
            }
            Err(e) => {
                if cancel.is_some_and(CancellationToken::is_cancelled) {
                    return None;
                }
                if e != "no_existing_local_project_dir" && e != "empty_readonly_turn_output" {
                    if let Some(rep) = reporter {
                        rep.set_phase(
                            "structuring_json",
                            format!("只读勘察阶段退出（{e}），正在基于已收集代码证据生成方案…"),
                        );
                    }
                    tracing::warn!(
                        "[zap-agent-teams] call_planner_llm read-only turn fell back to aux call: {e}"
                    );
                }
            }
        }
    }

    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return None;
    }
    if let Some(rep) = reporter {
        if readonly_prose_findings.is_none() {
            rep.set_phase("structuring_json", "正在生成结构化需求分析与智能体勾选…");
        }
    }

    let prov_opt = (!lead_model.trim().is_empty()).then_some(lead_model.trim());
    let mut rt = zap_coding::CodingRuntimeConfig::from_config(
        config,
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
    let sid = format!("team-planner-{}", uuid::Uuid::new_v4());
    let provider = tokio::task::spawn_blocking(move || factory.build(&coding_cfg, Some(&sid)))
        .await
        .ok()?
        .ok()?;

    let final_prompt = match readonly_prose_findings {
        Some(findings) => format!(
            "{prompt}\n\n[Read-Only Codebase Inspection Findings Already Collected]\n{findings}\n\nConvert the findings above into the EXACT required raw JSON object ONLY (no markdown fences)."
        ),
        None => prompt,
    };

    let lead_memory = build_lead_agent_memory_context(lead_agent_id, goal).await;
    let msgs = build_lead_messages(lead_memory, &final_prompt, images);
    let raw = match stream_aux_completion_with_retry_observed(
        &provider,
        &msgs,
        &options,
        180,
        2,
        "call_planner_llm",
        cancel,
        reporter,
    )
    .await
    {
        Ok(text) => text,
        Err(e) => {
            tracing::warn!("[zap-agent-teams] call_planner_llm failed: {e}");
            return None;
        }
    };
    match parse_json_from_text::<LlmPlanOutput>(&raw) {
        Ok(parsed) => Some((parsed, observed_lead_sid)),
        Err(err) => {
            tracing::warn!(
                "[zap-agent-teams] call_planner_llm failed to parse JSON ({err}, len={}): {}",
                raw.len(),
                truncate_chars_safe(&raw, 300)
            );
            None
        }
    }
}

pub(crate) fn extract_json_object(raw: &str) -> Option<&str> {
    let start = raw.find('{')?;
    let end = raw.rfind('}')?;
    (end >= start).then_some(&raw[start..=end])
}

fn default_run_title(goal: &str, mode: &str) -> String {
    let first_line = goal
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or(goal)
        .trim();
    let short = truncate_chars_safe(first_line, 32);
    if mode == "triage" {
        format!("联合会诊：{short}")
    } else {
        short
    }
}

fn default_acceptance_for_domain(domain: &str, mode: &str) -> String {
    if mode == "triage" {
        return "只读定位真实文件路径、行号与根因证据，不修改业务代码。".to_string();
    }
    match domain {
        "sql" => "表结构与约束完整，发布准确 DDL 契约。".to_string(),
        "backend" => "对齐表结构与锁定接口契约，编译/语法校验通过。".to_string(),
        "frontend" | "mobile" => "对齐接口契约完成页面交互，构建/类型校验无报错。".to_string(),
        _ => "按分工完成改动并通过基础语法/构建检查。".to_string(),
    }
}

fn match_custom_project<'a>(
    project_id: &str,
    domain: &str,
    custom_projects: &'a [TeamProjectPreset],
) -> Option<&'a TeamProjectPreset> {
    let pid = project_id.trim();
    if !pid.is_empty() {
        if let Some(p) = custom_projects
            .iter()
            .find(|p| p.id == pid || p.name.eq_ignore_ascii_case(pid))
        {
            return Some(p);
        }
    }
    let dom = normalize_domain(domain);
    let matches: Vec<&TeamProjectPreset> = custom_projects
        .iter()
        .filter(|p| normalize_domain(&p.domain) == dom)
        .collect();
    if matches.len() == 1 {
        return Some(matches[0]);
    }
    None
}

fn default_avatar_for_domain(domain: &str) -> &'static str {
    match domain {
        "sql" => "sql_alchemist",
        "backend" => "backend_geek",
        "frontend" => "frontend_artist",
        "mobile" => "mobile_ranger",
        "qa" => "qa_detective",
        _ => "whale_maid",
    }
}

fn build_heuristic_plan(
    goal: &str,
    mode: &str,
    custom_projects: &[TeamProjectPreset],
) -> LlmPlanOutput {
    if !custom_projects.is_empty() {
        let mut tasks = Vec::new();
        if mode == "triage" {
            for (idx, p) in custom_projects.iter().enumerate() {
                tasks.push(LlmPlannedTask {
                    key: format!("t{}", idx + 1),
                    project_id: p.id.clone(),
                    domain: normalize_domain(&p.domain),
                    agent_id: p.agent_id.clone(),
                    selected: true,
                    reason: String::new(),
                    title: format!("排查「{}」代码与数据线索", p.name),
                    description: format!(
                        "针对问题「{goal}」，只读勘察项目「{}」相关代码并输出关键证据与根因判断。",
                        p.name
                    ),
                    acceptance_criteria: default_acceptance_for_domain(&p.domain, "triage"),
                    depends_on: Vec::new(),
                });
            }
            return LlmPlanOutput {
                title: default_run_title(goal, mode),
                requires_db: goal_implies_db(goal),
                execution_plan: String::new(),
                clarifications: Vec::new(),
                tasks,
            };
        }

        let rank = |d: &str| match d {
            "sql" => 0usize,
            "backend" => 1,
            "frontend" => 2,
            "mobile" => 2,
            "general" => 3,
            "qa" => 4,
            _ => 3,
        };
        let mut ordered: Vec<&TeamProjectPreset> = custom_projects.iter().collect();
        ordered.sort_by_key(|p| (rank(&normalize_domain(&p.domain)), p.sort_order));

        for (idx, p) in ordered.into_iter().enumerate() {
            let dom = normalize_domain(&p.domain);
            let key = format!("t{}", idx + 1);
            tasks.push(LlmPlannedTask {
                key: key.clone(),
                project_id: p.id.clone(),
                domain: dom.clone(),
                agent_id: p.agent_id.clone(),
                selected: true,
                reason: String::new(),
                title: format!("{} · 落地改造", p.name),
                description: format!("围绕需求「{goal}」完成项目「{}」的开发修改，并在需要时通过 team_publish_contract 发布契约。", p.name),
                acceptance_criteria: default_acceptance_for_domain(&dom, "pipeline"),
                depends_on: Vec::new(),
            });
        }
        return LlmPlanOutput {
            title: default_run_title(goal, mode),
            requires_db: goal_implies_db(goal),
            execution_plan: format!(
                "### 执行计划\n1. 先完成执行计划确认与表结构设计（如涉及数据库）。\n2. 主控基于定稿表结构统一约定接口、字典码值与权限标识。\n3. 由各绑定项目智能体并发推进代码实现与交叉验收。"
            ),
            clarifications: Vec::new(),
            tasks,
        };
    }

    let low = goal.to_ascii_lowercase();
    let only_backend =
        (low.contains("只改后端") || low.contains("仅后端") || low.contains("纯后端"))
            && !low.contains("前端");
    let only_frontend =
        (low.contains("只改前端") || low.contains("仅前端") || low.contains("纯前端"))
            && !low.contains("后端");
    let has_mobile = low.contains("移动")
        || low.contains("小程序")
        || low.contains("app")
        || low.contains("mobile")
        || low.contains("uniapp")
        || low.contains("h5");
    let has_sql = goal_implies_db(goal);

    let mut tasks = Vec::new();
    if mode == "triage" {
        for (idx, (dom, label)) in [
            ("backend", "后端智能体 · 排查接口路由、业务逻辑与 SQL 线索"),
            ("frontend", "前端智能体 · 排查请求传参、响应解包与页面渲染"),
        ]
        .iter()
        .enumerate()
        {
            tasks.push(LlmPlannedTask {
                key: format!("t{}", idx + 1),
                project_id: String::new(),
                domain: (*dom).to_string(),
                agent_id: String::new(),
                selected: true,
                reason: String::new(),
                title: (*label).to_string(),
                description: format!(
                    "针对问题「{goal}」，只读勘察对应项目代码并输出关键代码证据与根因判断。"
                ),
                acceptance_criteria: default_acceptance_for_domain(dom, "triage"),
                depends_on: Vec::new(),
            });
        }
        if has_mobile {
            tasks.push(LlmPlannedTask {
                key: "t3".to_string(),
                project_id: String::new(),
                domain: "mobile".to_string(),
                agent_id: String::new(),
                selected: true,
                reason: String::new(),
                title: "移动端智能体 · 排查移动端请求与页面兼容".to_string(),
                description: format!("针对问题「{goal}」，只读勘察移动端代码并输出排查证据。"),
                acceptance_criteria: default_acceptance_for_domain("mobile", "triage"),
                depends_on: Vec::new(),
            });
        }
        return LlmPlanOutput {
            title: default_run_title(goal, mode),
            requires_db: false,
            execution_plan: String::new(),
            clarifications: Vec::new(),
            tasks,
        };
    }

    if !only_frontend {
        tasks.push(LlmPlannedTask {
            key: "t_backend".to_string(),
            project_id: String::new(),
            domain: "backend".to_string(),
            agent_id: String::new(),
            selected: true,
            reason: String::new(),
            title: "后端智能体 · 服务端接口与数据层改造".to_string(),
            description: format!(
                "围绕需求「{goal}」实现后端接口、校验逻辑与实体/Mapper 改造，严格对齐锁定契约。"
            ),
            acceptance_criteria: default_acceptance_for_domain("backend", "pipeline"),
            depends_on: Vec::new(),
        });
    }
    if !only_backend {
        tasks.push(LlmPlannedTask {
            key: "t_frontend".to_string(),
            project_id: String::new(),
            domain: "frontend".to_string(),
            agent_id: String::new(),
            selected: true,
            reason: String::new(),
            title: "前端智能体 · 管理/Web 页面与接口联调".to_string(),
            description: format!(
                "围绕需求「{goal}」严格按照统一接口契约完成前端页面、组件交互与状态流转。"
            ),
            acceptance_criteria: default_acceptance_for_domain("frontend", "pipeline"),
            depends_on: Vec::new(),
        });
    }
    if has_mobile {
        tasks.push(LlmPlannedTask {
            key: "t_mobile".to_string(),
            project_id: String::new(),
            domain: "mobile".to_string(),
            agent_id: String::new(),
            selected: true,
            reason: String::new(),
            title: "移动端智能体 · 移动端/小程序页面对接".to_string(),
            description: format!(
                "围绕需求「{goal}」严格按照统一接口契约完成移动端页面适配与交互实现。"
            ),
            acceptance_criteria: default_acceptance_for_domain("mobile", "pipeline"),
            depends_on: Vec::new(),
        });
    }

    LlmPlanOutput {
        title: default_run_title(goal, mode),
        requires_db: has_sql,
        execution_plan: format!(
            "### 执行计划\n- 任务目标：{goal}\n- 自动生成智能体：{}\n- 是否涉及数据库表结构设计：{}\n- 请先确认或增删智能体并各自绑定代码项目，确认后{}",
            tasks.iter().map(|t| t.title.as_str()).collect::<Vec<_>>().join("、"),
            if has_sql { "是" } else { "否" },
            if has_sql {
                "由 SQL 智能体依据绑定的后端项目出表结构供你拍板。"
            } else {
                "由主控锁定前后端接口并并发开工。"
            }
        ),
        clarifications: Vec::new(),
        tasks,
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct AnalyzeNewRunRequest {
    pub(crate) run_id: Option<String>,
    pub(crate) goal: String,
    pub(crate) mode: String,
    pub(crate) lead_model: Option<String>,
    pub(crate) lead_agent_id: Option<String>,
    pub(crate) sql_agent_id: Option<String>,
    pub(crate) selected_projects: Vec<TeamProjectPreset>,
    pub(crate) images: Vec<TeamImage>,
}

#[derive(Debug, Clone, Default, serde::Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NewRunAnalyzedAgent {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) key: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) selected: bool,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) project_id: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) project_name: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) domain: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) working_dir: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) agent_id: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) agent_label: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) wave_order: usize,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) depends_on: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) title: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) description: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) acceptance_criteria: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) reason: String,
}

#[derive(Debug, Clone, Default, serde::Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NewRunAnalysisResult {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) title: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) requires_db: bool,
    #[serde(
        default,
        alias = "executionPlan",
        deserialize_with = "deserialize_null_default"
    )]
    pub(crate) analysis: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) clarifications: Vec<PlanClarificationItem>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) agents: Vec<NewRunAnalyzedAgent>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) lead_session_id: String,
}

fn find_agent_label(agents: &[NeuralAgent], aid: &str) -> String {
    let clean = aid.trim();
    if clean.is_empty() || clean == "none" {
        return String::new();
    }
    agents
        .iter()
        .find(|a| a.id == clean)
        .map(|a| a.label.clone())
        .unwrap_or_default()
}

fn normalize_new_run_analysis(
    out: LlmPlanOutput,
    goal: &str,
    mode: &str,
    effective_projects: &[TeamProjectPreset],
    presets: &[RoleBindingPreset],
    agents: &[NeuralAgent],
    sql_agent_id_override: Option<&str>,
) -> Result<NewRunAnalysisResult, String> {
    let norm_mode = if mode.trim().eq_ignore_ascii_case("triage") {
        "triage"
    } else {
        "pipeline"
    };
    let preset_map: HashMap<String, RoleBindingPreset> = presets
        .iter()
        .cloned()
        .map(|p| (normalize_domain(&p.domain), p))
        .collect();
    let title = if out.title.trim().is_empty() {
        default_run_title(goal, norm_mode)
    } else {
        truncate_chars_safe(out.title.trim(), 72)
    };
    let clarifications = normalize_llm_clarifications(out.clarifications);
    let analysis = out.execution_plan.trim().to_string();

    let mut matched_project_indices = std::collections::HashSet::new();
    let mut entries: Vec<NewRunAnalyzedAgent> = Vec::new();
    let mut raw_deps_by_idx: Vec<Vec<String>> = Vec::new();
    let mut ref_to_agent_key: HashMap<String, String> = HashMap::new();
    let mut matched_by_proj: HashMap<usize, LlmPlannedTask> = HashMap::new();
    let mut extra_tasks: Vec<LlmPlannedTask> = Vec::new();

    for task in out.tasks {
        let pid = task.project_id.trim();
        let dom = normalize_domain(&task.domain);
        let proj_idx = if !pid.is_empty() {
            effective_projects
                .iter()
                .position(|p| p.id == pid || p.name.eq_ignore_ascii_case(pid))
        } else {
            None
        }
        .or_else(|| {
            let matches: Vec<usize> = effective_projects
                .iter()
                .enumerate()
                .filter(|(i, p)| {
                    !matched_project_indices.contains(i) && normalize_domain(&p.domain) == dom
                })
                .map(|(i, _)| i)
                .collect();
            if matches.len() == 1 {
                Some(matches[0])
            } else {
                None
            }
        });
        if let Some(idx) = proj_idx {
            if matched_project_indices.insert(idx) {
                matched_by_proj.insert(idx, task);
            } else {
                extra_tasks.push(task);
            }
        } else {
            extra_tasks.push(task);
        }
    }

    let resolved_sql_agent = sql_agent_id_override
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "none" && agents.iter().any(|a| a.id == *s))
        .map(str::to_string)
        .unwrap_or_else(|| resolve_agent_id_for_domain("", "sql", &preset_map, agents));

    // 先按关联项目顺序展开全部关联项目（主控判定未涉及的也一并列出且 selected=false，方便用户透明确认勾选）
    for (idx, p) in effective_projects.iter().enumerate() {
        let dom = normalize_domain(&p.domain);
        let hit = matched_by_proj.remove(&idx);
        let selected = hit.as_ref().map(|t| t.selected).unwrap_or(false);
        let llm_aid = hit.as_ref().map(|t| t.agent_id.trim()).unwrap_or("");
        let chosen_aid =
            if !llm_aid.is_empty() && llm_aid != "none" && agents.iter().any(|a| a.id == llm_aid) {
                llm_aid.to_string()
            } else if dom == "sql" && resolved_sql_agent != "none" {
                resolved_sql_agent.clone()
            } else {
                resolve_agent_id_for_domain(&p.agent_id, &dom, &preset_map, agents)
            };
        let agent_label = find_agent_label(agents, &chosen_aid);
        let entry_key = format!("a{}", entries.len() + 1);
        let raw_deps = hit
            .as_ref()
            .map(|t| t.depends_on.clone())
            .unwrap_or_default();
        if let Some(ref h) = hit {
            if !h.key.trim().is_empty() {
                ref_to_agent_key.insert(h.key.trim().to_ascii_lowercase(), entry_key.clone());
            }
            if !h.project_id.trim().is_empty() {
                ref_to_agent_key
                    .entry(h.project_id.trim().to_ascii_lowercase())
                    .or_insert_with(|| entry_key.clone());
            }
        }
        if !p.id.trim().is_empty() {
            ref_to_agent_key
                .entry(p.id.trim().to_ascii_lowercase())
                .or_insert_with(|| entry_key.clone());
        }
        if !p.name.trim().is_empty() {
            ref_to_agent_key
                .entry(p.name.trim().to_ascii_lowercase())
                .or_insert_with(|| entry_key.clone());
        }
        ref_to_agent_key.insert(entry_key.to_ascii_lowercase(), entry_key.clone());
        let task_title = hit
            .as_ref()
            .map(|t| t.title.trim())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("{} · {}", p.name, domain_badge_cn(&dom)));
        let description = if !selected {
            String::new()
        } else {
            hit.as_ref()
                .map(|t| t.description.trim())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("围绕需求完成「{}」改造。", p.name))
        };
        let acceptance_criteria = hit
            .as_ref()
            .map(|t| t.acceptance_criteria.trim())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| default_acceptance_for_domain(&dom, norm_mode));
        let reason = hit
            .as_ref()
            .map(|t| t.reason.trim())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                if selected {
                    "主控分析关联代码后判定该项目涉及本次需求".to_string()
                } else {
                    "主控分析关联代码后判定本次需求暂不涉及该项目".to_string()
                }
            });
        entries.push(NewRunAnalyzedAgent {
            key: entry_key,
            selected,
            project_id: p.id.clone(),
            project_name: p.name.clone(),
            domain: dom,
            working_dir: p.working_dir.clone(),
            agent_id: chosen_aid,
            agent_label,
            wave_order: if selected { 1 } else { 0 },
            depends_on: Vec::new(),
            title: task_title,
            description,
            acceptance_criteria,
            reason,
        });
        raw_deps_by_idx.push(raw_deps);
    }

    // 补充主控额外拆出的角色（例如独立 SQL 成员或未预设的新角色）
    let fallback_sql_wd = effective_projects
        .iter()
        .find(|p| normalize_domain(&p.domain) == "sql")
        .or_else(|| {
            effective_projects
                .iter()
                .find(|p| normalize_domain(&p.domain) == "backend")
        })
        .or_else(|| effective_projects.first())
        .map(|p| p.working_dir.clone())
        .unwrap_or_default();

    for extra in extra_tasks {
        let dom = normalize_domain(&extra.domain);
        if dom == "sql" && entries.iter().any(|e| e.domain == "sql") {
            if let Some(sql_e) = entries.iter_mut().find(|e| e.domain == "sql") {
                if !extra.key.trim().is_empty() {
                    ref_to_agent_key
                        .insert(extra.key.trim().to_ascii_lowercase(), sql_e.key.clone());
                }
                if extra.selected {
                    sql_e.selected = true;
                    sql_e.wave_order = 1;
                    if sql_e.description.trim().is_empty() && !extra.description.trim().is_empty() {
                        sql_e.description = extra.description.trim().to_string();
                    }
                    if !extra.reason.trim().is_empty() {
                        sql_e.reason = extra.reason.trim().to_string();
                    }
                }
            }
            continue;
        }
        if !extra.selected {
            continue;
        }
        let llm_aid = extra.agent_id.trim();
        let chosen_aid =
            if !llm_aid.is_empty() && llm_aid != "none" && agents.iter().any(|a| a.id == llm_aid) {
                llm_aid.to_string()
            } else if dom == "sql" && resolved_sql_agent != "none" {
                resolved_sql_agent.clone()
            } else {
                resolve_agent_id_for_domain("", &dom, &preset_map, agents)
            };
        let agent_label = find_agent_label(agents, &chosen_aid);
        let wd = if dom == "sql" {
            fallback_sql_wd.clone()
        } else {
            effective_projects
                .iter()
                .find(|p| normalize_domain(&p.domain) == dom)
                .map(|p| p.working_dir.clone())
                .unwrap_or_default()
        };
        let proj_name = if dom == "sql" {
            "SQL增量脚本".to_string()
        } else {
            domain_badge_cn(&dom).to_string()
        };
        let entry_key = format!("a{}", entries.len() + 1);
        if !extra.key.trim().is_empty() {
            ref_to_agent_key.insert(extra.key.trim().to_ascii_lowercase(), entry_key.clone());
        }
        if !extra.project_id.trim().is_empty() {
            ref_to_agent_key
                .entry(extra.project_id.trim().to_ascii_lowercase())
                .or_insert_with(|| entry_key.clone());
        }
        ref_to_agent_key.insert(entry_key.to_ascii_lowercase(), entry_key.clone());
        entries.push(NewRunAnalyzedAgent {
            key: entry_key,
            selected: true,
            project_id: extra.project_id.trim().to_string(),
            project_name: proj_name,
            domain: dom.clone(),
            working_dir: wd,
            agent_id: chosen_aid,
            agent_label,
            wave_order: 1,
            depends_on: Vec::new(),
            title: if extra.title.trim().is_empty() {
                format!("{} 智能体", domain_badge_cn(&dom))
            } else {
                extra.title.trim().to_string()
            },
            description: extra.description.trim().to_string(),
            acceptance_criteria: if extra.acceptance_criteria.trim().is_empty() {
                default_acceptance_for_domain(&dom, norm_mode)
            } else {
                extra.acceptance_criteria.trim().to_string()
            },
            reason: if extra.reason.trim().is_empty() {
                "主控根据需求拆出该独立智能体".to_string()
            } else {
                extra.reason.trim().to_string()
            },
        });
        raw_deps_by_idx.push(extra.depends_on);
    }

    let requires_db = norm_mode == "pipeline"
        && (out.requires_db || entries.iter().any(|e| e.selected && e.domain == "sql"));

    if requires_db {
        if let Some(sql_e) = entries.iter_mut().find(|e| e.domain == "sql") {
            sql_e.selected = true;
            sql_e.wave_order = 1;
            if sql_e.agent_id == "none" && resolved_sql_agent != "none" {
                sql_e.agent_id = resolved_sql_agent.clone();
                sql_e.agent_label = find_agent_label(agents, &sql_e.agent_id);
            }
        } else {
            let sql_label = find_agent_label(agents, &resolved_sql_agent);
            ref_to_agent_key.insert("a_sql".to_string(), "a_sql".to_string());
            entries.insert(
                0,
                NewRunAnalyzedAgent {
                    key: "a_sql".to_string(),
                    selected: true,
                    project_id: String::new(),
                    project_name: "SQL增量脚本".to_string(),
                    domain: "sql".to_string(),
                    working_dir: fallback_sql_wd,
                    agent_id: resolved_sql_agent,
                    agent_label: sql_label,
                    wave_order: 1,
                    depends_on: Vec::new(),
                    title: "数据库建表 / 增量脚本 (SQL)".to_string(),
                    description: format!(
                        "围绕需求「{}」只读查阅数据库规范并产出完整可执行的 DDL/DML 脚本（不写本地 .sql 文件）。",
                        truncate_chars_safe(goal, 260)
                    ),
                    acceptance_criteria: default_acceptance_for_domain("sql", norm_mode),
                    reason: "主控分析判定本需求涉及建表或改表，自动勾选独立 SQL 智能体排在第 1 批".to_string(),
                },
            );
            raw_deps_by_idx.insert(0, Vec::new());
        }
    }

    if !entries.iter().any(|e| e.selected) {
        return Err("主控分析结果未勾选任何智能体，请检查需求描述或重试分析".to_string());
    }

    // 第二遍：将主控显式声明的 `depends_on` 解析为规范化的 `agent.key` 列表，并计算真实拓扑波次 `wave_order`
    let mut selected_domain_to_keys: HashMap<String, Vec<String>> = HashMap::new();
    let mut selected_sql_keys: Vec<String> = Vec::new();
    let mut selected_non_qa_keys: Vec<String> = Vec::new();
    for e in &entries {
        if !e.selected {
            continue;
        }
        selected_domain_to_keys
            .entry(e.domain.clone())
            .or_default()
            .push(e.key.clone());
        if e.domain == "sql" {
            selected_sql_keys.push(e.key.clone());
        }
        if e.domain != "qa" {
            selected_non_qa_keys.push(e.key.clone());
        }
    }
    for (idx, e) in entries.iter_mut().enumerate() {
        if !e.selected {
            e.depends_on.clear();
            e.wave_order = 0;
            continue;
        }
        if norm_mode == "triage" || e.domain == "sql" {
            e.depends_on.clear();
            continue;
        }
        let raw_deps = raw_deps_by_idx.get(idx).map(Vec::as_slice).unwrap_or(&[]);
        let mut resolved = resolve_planned_dep_refs(
            raw_deps,
            &e.key,
            &ref_to_agent_key,
            &selected_domain_to_keys,
        );
        if resolved.is_empty() {
            if e.domain == "qa" {
                resolved = selected_non_qa_keys
                    .iter()
                    .filter(|k| k.as_str() != e.key)
                    .cloned()
                    .collect();
            } else if !selected_sql_keys.is_empty() {
                resolved = selected_sql_keys
                    .iter()
                    .filter(|k| k.as_str() != e.key)
                    .cloned()
                    .collect();
            }
        }
        e.depends_on = resolved;
    }
    assign_analyzed_agent_waves(&mut entries);

    let final_analysis = if !analysis.is_empty() {
        analysis
    } else {
        let chosen_names: Vec<String> = entries
            .iter()
            .filter(|e| e.selected)
            .map(|e| {
                if e.agent_label.is_empty() {
                    e.project_name.clone()
                } else {
                    format!("{}（{}）", e.project_name, e.agent_label)
                }
            })
            .collect();
        format!(
            "### 主控需求分析\n- 需求目标：{}\n- 涉及改表：{}\n- 已勾选智能体：{}",
            truncate_chars_safe(goal, 300),
            if requires_db { "是" } else { "否" },
            chosen_names.join("、")
        )
    };

    Ok(NewRunAnalysisResult {
        title,
        requires_db,
        analysis: final_analysis,
        clarifications,
        agents: entries,
        lead_session_id: String::new(),
    })
}

/// 入口 1（新建任务单 / 草稿重新分析）：主控先以严格只读模式查阅全部关联项目源码分析用户需求，
/// 再按需求从已配置智能体中精准勾选受影响的关联项目与对应智能体。
pub(crate) async fn analyze_new_run_with_lead(
    host: &Arc<dyn TeamHost>,
    req: &AnalyzeNewRunRequest,
    current_working_dir: &Path,
) -> Result<NewRunAnalysisResult, String> {
    analyze_new_run_with_lead_observed(host, req, current_working_dir, None, None).await
}

pub(crate) async fn analyze_new_run_with_lead_observed(
    host: &Arc<dyn TeamHost>,
    req: &AnalyzeNewRunRequest,
    current_working_dir: &Path,
    cancel: Option<&CancellationToken>,
    reporter: Option<&LeadAnalysisReporter>,
) -> Result<NewRunAnalysisResult, String> {
    let goal = req.goal.trim();
    if goal.is_empty() && req.images.is_empty() {
        return Err("请先输入需求目标或上传参考截图，再让主控分析".to_string());
    }
    let goal_text = if goal.is_empty() {
        "请结合附带的参考图与关联项目代码分析需求并勾选对应智能体。".to_string()
    } else {
        goal.to_string()
    };
    let norm_mode = if req.mode.trim().eq_ignore_ascii_case("triage") {
        "triage"
    } else {
        "pipeline"
    };

    let host_clone = Arc::clone(host);
    let (global_cfg, presets, custom_projects, agents, projects) =
        tokio::task::spawn_blocking(move || {
            let (cfg, presets, custom_projects) = with_team_store(|s| {
                Ok((
                    load_config_conn(&s.conn),
                    load_role_presets_conn(&s.conn)?,
                    load_custom_projects_conn(&s.conn)?,
                ))
            })?;
            let agents = zap_neural_memory::list_neural_agents().unwrap_or_default();
            let projects = host_clone.list_projects();
            Ok::<_, String>((cfg, presets, custom_projects, agents, projects))
        })
        .await
        .map_err(|e| format!("加载分析上下文失败: {e}"))??;

    let effective_projects: Vec<TeamProjectPreset> = if !req.selected_projects.is_empty() {
        req.selected_projects.clone()
    } else {
        custom_projects
    };
    if effective_projects.is_empty() {
        return Err("请先添加至少 1 个关联项目目录，再发起主控分析".to_string());
    }

    let config =
        crate::host::load_config().map_err(|e| format!("主控分析失败：无法读取模型配置（{e}）"))?;
    let default_model = config.effective_model_selection().unwrap_or_default();
    let lead_model = req
        .lead_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            (!global_cfg.default_model.trim().is_empty())
                .then(|| global_cfg.default_model.trim().to_string())
        })
        .unwrap_or(default_model);
    let lead_agent_id = resolve_lead_agent_id(
        req.lead_agent_id.as_deref(),
        &global_cfg.default_lead_agent_id,
    );

    let req_run_id = req.run_id.as_deref().unwrap_or("").trim();
    let (llm_plan, observed_lead_sid) = call_planner_llm(
        host,
        req_run_id,
        &config,
        &lead_model,
        &lead_agent_id,
        current_working_dir,
        &goal_text,
        norm_mode,
        &effective_projects,
        &agents,
        &projects,
        &req.images,
        &BTreeMap::new(),
        &global_cfg.prompt_templates,
        cancel,
        reporter,
        req_run_id.is_empty(),
    )
    .await
    .ok_or_else(|| {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return "已手动停止主控分析".to_string();
        }
        let model_label = if lead_model.trim().is_empty() {
            "默认主控模型"
        } else {
            lead_model.trim()
        };
        format!("主控模型「{model_label}」未能完成需求分析与智能体勾选，请检查模型状态后重试")
    })?;

    let mut normalized = normalize_new_run_analysis(
        llm_plan,
        &goal_text,
        norm_mode,
        &effective_projects,
        &presets,
        &agents,
        req.sql_agent_id.as_deref(),
    )?;
    if let Some(sid) = observed_lead_sid {
        normalized.lead_session_id = sid;
    } else if let Some(rep) = reporter {
        let rep_sid = rep.session_id();
        if !rep_sid.is_empty() {
            normalized.lead_session_id = rep_sid;
        }
    }
    Ok(normalized)
}

#[allow(clippy::too_many_arguments)]
fn build_tasks_from_analyzed_agents(
    host: &dyn TeamHost,
    run_id: &str,
    goal_text: &str,
    norm_mode: &str,
    lead_model: &str,
    checked: Vec<NewRunAnalyzedAgent>,
    preset_map: &HashMap<String, RoleBindingPreset>,
    agents: &[NeuralAgent],
    now: &str,
) -> Vec<TeamTask> {
    let mut tasks: Vec<TeamTask> = Vec::with_capacity(checked.len());
    let mut sql_task_ids: Vec<String> = Vec::new();
    let mut non_qa_ids: Vec<String> = Vec::new();
    let mut ref_to_tid: HashMap<String, String> = HashMap::new();
    let mut domain_to_tids: HashMap<String, Vec<String>> = HashMap::new();
    let mut wave_to_tids: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    let mut allocated: Vec<(String, NewRunAnalyzedAgent)> = Vec::with_capacity(checked.len());
    for item in checked {
        let tid = new_team_id("tsk");
        let dom = normalize_domain(&item.domain);
        if !item.key.trim().is_empty() {
            ref_to_tid.insert(item.key.trim().to_ascii_lowercase(), tid.clone());
        }
        if !item.project_id.trim().is_empty() {
            ref_to_tid
                .entry(item.project_id.trim().to_ascii_lowercase())
                .or_insert_with(|| tid.clone());
        }
        if !item.project_name.trim().is_empty() {
            ref_to_tid
                .entry(item.project_name.trim().to_ascii_lowercase())
                .or_insert_with(|| tid.clone());
        }
        ref_to_tid.insert(tid.to_ascii_lowercase(), tid.clone());
        domain_to_tids
            .entry(dom.clone())
            .or_default()
            .push(tid.clone());
        if item.wave_order > 0 {
            wave_to_tids
                .entry(item.wave_order)
                .or_default()
                .push(tid.clone());
        }
        if dom == "sql" {
            sql_task_ids.push(tid.clone());
        }
        if dom != "qa" {
            non_qa_ids.push(tid.clone());
        }
        allocated.push((tid, item));
    }

    for (idx, (tid, item)) in allocated.into_iter().enumerate() {
        let dom = normalize_domain(&item.domain);
        let wd = clean_path_str(&item.working_dir);
        let aid = resolve_agent_id_for_domain(&item.agent_id, &dom, preset_map, agents);
        let agent_label = find_agent_label(agents, &aid);
        let deps = if norm_mode == "triage" || dom == "sql" {
            Vec::new()
        } else {
            let mut explicit =
                resolve_planned_dep_refs(&item.depends_on, &tid, &ref_to_tid, &domain_to_tids);
            if explicit.is_empty() {
                if dom == "qa" {
                    explicit = non_qa_ids
                        .iter()
                        .filter(|id| id.as_str() != tid)
                        .cloned()
                        .collect();
                } else if item.wave_order > 1 {
                    // 兼容未携带显式 dependsOn 的客户端/历史载荷：按最近的上一波次建立前置依赖，
                    // 不再限定仅在存在 sql 成员时生效（支持纯文档总装、跨仓汇总等任意多波次协作）。
                    if let Some((_, prev_wave_ids)) =
                        wave_to_tids.range(..item.wave_order).next_back()
                    {
                        explicit = prev_wave_ids
                            .iter()
                            .filter(|id| id.as_str() != tid)
                            .cloned()
                            .collect();
                    } else if !sql_task_ids.is_empty() {
                        explicit = sql_task_ids
                            .iter()
                            .filter(|id| id.as_str() != tid)
                            .cloned()
                            .collect();
                    }
                } else if !sql_task_ids.is_empty() {
                    explicit = sql_task_ids
                        .iter()
                        .filter(|id| id.as_str() != tid)
                        .cloned()
                        .collect();
                }
            }
            explicit
        };
        let proj_hash = if wd.is_empty() {
            String::new()
        } else {
            host.hash_path(Path::new(&wd))
        };
        let title = if item.title.trim().is_empty() {
            if !item.project_name.trim().is_empty() {
                format!("{} · {}", item.project_name.trim(), domain_badge_cn(&dom))
            } else {
                format!("{} 智能体", domain_badge_cn(&dom))
            }
        } else {
            item.title.trim().to_string()
        };
        let description = if item.description.trim().is_empty() {
            if !item.reason.trim().is_empty() {
                item.reason.trim().to_string()
            } else {
                format!(
                    "围绕需求「{}」完成本端改造。",
                    truncate_chars_safe(goal_text, 180)
                )
            }
        } else {
            item.description.trim().to_string()
        };
        let acceptance = if item.acceptance_criteria.trim().is_empty() {
            default_acceptance_for_domain(&dom, norm_mode)
        } else {
            item.acceptance_criteria.trim().to_string()
        };
        tasks.push(TeamTask {
            id: tid,
            run_id: run_id.to_string(),
            domain: dom.clone(),
            title,
            description,
            acceptance_criteria: acceptance,
            depends_on: deps,
            wave: 1,
            sort_order: idx,
            project_slot_id: item.project_id,
            project_name: item.project_name,
            avatar_id: default_avatar_for_domain(&dom).to_string(),
            working_dir: wd,
            project_hash: proj_hash,
            agent_id: aid,
            agent_label,
            model: lead_model.to_string(),
            session_id: String::new(),
            custom_prompt: String::new(),
            images: Vec::new(),
            revision_note: String::new(),
            status: "pending".to_string(),
            attempt: 0,
            attempt_id: String::new(),
            repair_count: 0,
            contract_summary: String::new(),
            last_output_excerpt: String::new(),
            verify_verdict: String::new(),
            verify_feedback: String::new(),
            touched_files: Vec::new(),
            round_touched_files: Vec::new(),
            delivered_sql: String::new(),
            rework_sql: String::new(),
            round_duration_secs: 0,
            active_started_at: String::new(),
            started_at: String::new(),
            updated_at: now.to_string(),
            finished_at: String::new(),
        });
    }
    if compute_and_assign_waves(&mut tasks).is_err() {
        for t in &mut tasks {
            t.depends_on.clear();
        }
        let _ = compute_and_assign_waves(&mut tasks);
    }
    tasks
}

/// 当用户在新建弹窗已完成「主控分析需求 + 勾选智能体」确认后，直接落地任务单与已勾选成员，避免重复调用主控模型。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn create_run_from_analyzed_plan(
    host: &dyn TeamHost,
    user_goal: &str,
    mode: &str,
    lead_model_override: Option<&str>,
    lead_agent_id_override: Option<&str>,
    sql_agent_id_override: Option<&str>,
    selected_projects: &[TeamProjectPreset],
    images: Vec<TeamImage>,
    prompt_overrides: BTreeMap<String, String>,
    analyzed: NewRunAnalysisResult,
) -> Result<TeamRunDetail, String> {
    let checked: Vec<NewRunAnalyzedAgent> =
        analyzed.agents.into_iter().filter(|a| a.selected).collect();
    if checked.is_empty() {
        return Err("请至少勾选 1 位智能体后再创建任务单".to_string());
    }
    let norm_mode = if mode.trim().eq_ignore_ascii_case("triage") {
        "triage"
    } else {
        "pipeline"
    };
    let goal_text = if user_goal.trim().is_empty() {
        "请根据附带参考图与主控分析完成跨项目协同任务。".to_string()
    } else {
        user_goal.trim().to_string()
    };

    let (global_cfg, presets, agents) = tokio::task::spawn_blocking(|| {
        let (cfg, presets) =
            with_team_store(|s| Ok((load_config_conn(&s.conn), load_role_presets_conn(&s.conn)?)))?;
        let agents = zap_neural_memory::list_neural_agents().unwrap_or_default();
        Ok::<_, String>((cfg, presets, agents))
    })
    .await
    .map_err(|e| format!("加载任务配置失败: {e}"))??;

    let preset_map: HashMap<String, RoleBindingPreset> = presets
        .into_iter()
        .map(|p| (normalize_domain(&p.domain), p))
        .collect();
    let config = crate::host::load_config()?;
    let default_model = config.effective_model_selection().unwrap_or_default();
    let lead_model = lead_model_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            (!global_cfg.default_model.trim().is_empty())
                .then(|| global_cfg.default_model.trim().to_string())
        })
        .unwrap_or(default_model);

    let run_id = new_team_id("run");
    let now = now_ts();
    let run_title = if analyzed.title.trim().is_empty() {
        default_run_title(&goal_text, norm_mode)
    } else {
        truncate_chars_safe(analyzed.title.trim(), 72)
    };

    let tasks = build_tasks_from_analyzed_agents(
        host,
        &run_id,
        &goal_text,
        norm_mode,
        &lead_model,
        checked,
        &preset_map,
        &agents,
        &now,
    );

    let requires_db = norm_mode == "pipeline"
        && (analyzed.requires_db || tasks.iter().any(|t| t.domain == "sql"));
    let resolved_sql_wd = tasks
        .iter()
        .find(|t| t.domain == "sql" && !t.working_dir.trim().is_empty())
        .or_else(|| {
            tasks
                .iter()
                .find(|t| t.domain == "backend" && !t.working_dir.trim().is_empty())
        })
        .or_else(|| tasks.iter().find(|t| !t.working_dir.trim().is_empty()))
        .map(|t| t.working_dir.clone())
        .unwrap_or_default();
    let resolved_sql_agent = tasks
        .iter()
        .find(|t| t.domain == "sql" && !t.agent_id.trim().is_empty() && t.agent_id != "none")
        .map(|t| t.agent_id.clone())
        .or_else(|| {
            sql_agent_id_override
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "none")
                .map(str::to_string)
        })
        .unwrap_or_else(|| "none".to_string());

    let stage = if norm_mode == "triage" {
        "triage"
    } else if requires_db {
        "sql_binding"
    } else {
        "team_binding"
    };

    let run = TeamRun {
        id: run_id.clone(),
        title: run_title,
        user_goal: goal_text,
        mode: norm_mode.to_string(),
        status: "draft".to_string(),
        stage: stage.to_string(),
        requires_db,
        execution_plan: analyzed.analysis.trim().to_string(),
        clarifications: analyzed.clarifications,
        sql_schema_draft: String::new(),
        interface_spec: String::new(),
        delivery_sql: String::new(),
        sql_working_dir: resolved_sql_wd,
        sql_agent_id: resolved_sql_agent,
        sql_model: String::new(),
        sql_session_id: String::new(),
        prompt_overrides,
        goal_images: images,
        bound_projects: merge_bound_projects(selected_projects, &tasks),
        revision: 1,
        auto_verify: global_cfg.auto_verify && norm_mode == "pipeline",
        max_repairs: if norm_mode == "pipeline" {
            global_cfg.max_repairs
        } else {
            0
        },
        lead_model,
        lead_agent_id: resolve_lead_agent_id(
            lead_agent_id_override,
            &global_cfg.default_lead_agent_id,
        ),
        lead_session_id: analyzed.lead_session_id.trim().to_string(),
        current_round_no: 1,
        source_triage_id: String::new(),
        synthesis_report: String::new(),
        created_at: now.clone(),
        updated_at: now,
        finished_at: String::new(),
    };

    tokio::task::spawn_blocking(move || {
        with_team_store(|store| {
            create_run_with_tasks_conn(&mut store.conn, &run, &tasks)?;
            let _ = append_event_conn(
                &store.conn,
                &run.id,
                "design_plan_ready",
                "",
                "lead_planner",
                &format!(
                    "主控已完成关联代码需求分析，并按已勾选的 {} 位智能体建立任务单。",
                    tasks.len()
                ),
                &run.execution_plan,
            );
            load_run_detail_conn(&store.conn, &run.id, 0)?
                .ok_or_else(|| "创建任务后读取失败".to_string())
        })
    })
    .await
    .map_err(|e| format!("保存新任务失败: {e}"))?
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct IncrementalCandidate {
    #[serde(default)]
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) domain: String,
    #[serde(default)]
    pub(crate) working_dir: String,
    #[serde(default)]
    pub(crate) notes: String,
    #[serde(default)]
    pub(crate) ref_task_ids: Vec<String>,
    #[serde(default)]
    pub(crate) images: Vec<TeamImage>,
}

#[derive(Debug, Clone, serde::Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct IncrementalTaskDraft {
    #[serde(default)]
    pub(crate) candidate_index: usize,
    #[serde(default = "default_true")]
    pub(crate) selected: bool,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) agent_id: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) reason: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) title: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) description: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) custom_prompt: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) acceptance_criteria: String,
}

#[derive(Debug, Clone, serde::Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct IncrementalPlanResult {
    #[serde(default)]
    pub(crate) analysis: String,
    pub(crate) tasks: Vec<IncrementalTaskDraft>,
    pub(crate) interface_spec_addition: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LlmIncrementalOutput {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    analysis: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    tasks: Vec<IncrementalTaskDraft>,
    #[serde(
        default,
        alias = "interface_spec_addition",
        deserialize_with = "deserialize_null_default"
    )]
    interface_spec_addition: String,
}

fn build_referenced_member_context(
    ref_ids: &[String],
    existing_tasks: &[TeamTask],
    contracts: &[TeamContract],
) -> String {
    let selected: Vec<&TeamTask> = if ref_ids.is_empty() {
        Vec::new()
    } else {
        existing_tasks
            .iter()
            .filter(|t| ref_ids.iter().any(|r| r == &t.id))
            .collect()
    };
    if selected.is_empty() {
        return String::new();
    }
    selected
        .iter()
        .map(|t| {
            let prompt_body = if !t.custom_prompt.trim().is_empty() {
                truncate_chars_safe(&t.custom_prompt, 900)
            } else if !t.description.trim().is_empty() {
                truncate_chars_safe(&t.description, 700)
            } else {
                "(无指令正文)".to_string()
            };
            let ctr = contracts
                .iter()
                .find(|c| c.from_task_id == t.id)
                .map(|c| {
                    format!(
                        "\n  - 已发布契约《{}》: {}",
                        c.title,
                        truncate_chars_safe(&c.schema_or_api, 700)
                    )
                })
                .unwrap_or_default();
            let excerpt = if !t.last_output_excerpt.trim().is_empty() {
                format!(
                    "\n  - 交付摘录: {}",
                    truncate_chars_safe(&t.last_output_excerpt, 500)
                )
            } else {
                String::new()
            };
            let files = if !t.touched_files.is_empty() {
                format!("\n  - 改动文件: {}", t.touched_files.join(", "))
            } else {
                String::new()
            };
            format!(
                "#### 引用成员 [{}] {} (`{}`)\n  - 原提示词/任务指令:\n{}\n{}{}{}",
                domain_badge_cn(&t.domain),
                if t.project_name.is_empty() {
                    &t.title
                } else {
                    &t.project_name
                },
                t.working_dir,
                prompt_body,
                ctr,
                excerpt,
                files
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// 针对途中/完成后新发现的涉及项目，主控先以只读模式查阅关联项目源码分析需求，再勾选需要的项目/智能体并生成专属分工与提示词（不改原有成员）。
pub(crate) async fn plan_incremental_tasks(
    host: &Arc<dyn TeamHost>,
    run: &TeamRun,
    existing_tasks: &[TeamTask],
    contracts: &[TeamContract],
    candidates: &[IncrementalCandidate],
    user_note: &str,
    current_working_dir: &Path,
) -> IncrementalPlanResult {
    plan_incremental_tasks_observed(
        host,
        run,
        existing_tasks,
        contracts,
        candidates,
        user_note,
        current_working_dir,
        None,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn plan_incremental_tasks_observed(
    host: &Arc<dyn TeamHost>,
    run: &TeamRun,
    existing_tasks: &[TeamTask],
    contracts: &[TeamContract],
    candidates: &[IncrementalCandidate],
    user_note: &str,
    current_working_dir: &Path,
    cancel: Option<&CancellationToken>,
    reporter: Option<&LeadAnalysisReporter>,
) -> IncrementalPlanResult {
    let (presets, agents) = tokio::task::spawn_blocking(|| {
        let presets = with_team_store(|s| load_role_presets_conn(&s.conn)).unwrap_or_default();
        let agents = zap_neural_memory::list_neural_agents().unwrap_or_default();
        (presets, agents)
    })
    .await
    .unwrap_or_default();
    let preset_map: HashMap<String, RoleBindingPreset> = presets
        .into_iter()
        .map(|p| (normalize_domain(&p.domain), p))
        .collect();

    let fallback_tasks: Vec<IncrementalTaskDraft> = candidates
        .iter()
        .enumerate()
        .map(|(idx, c)| {
            let dom = normalize_domain(&c.domain);
            let label = if c.name.trim().is_empty() {
                domain_badge_cn(&dom).to_string()
            } else {
                c.name.trim().to_string()
            };
            let note_part = user_note.trim();
            let desc = if !note_part.is_empty() {
                if c.notes.trim().is_empty() {
                    format!("结合项目「{label}」落地补充要求：{note_part}")
                } else {
                    format!("结合项目「{label}」（{}）落地补充要求：{note_part}", c.notes.trim())
                }
            } else if !c.notes.trim().is_empty() {
                format!("围绕当前需求完成「{label}」改造（{}）。", c.notes.trim())
            } else {
                format!(
                    "围绕目标「{}」完成「{label}」的对应改造与对齐。",
                    truncate_chars_safe(&run.user_goal, 120)
                )
            };
            let ref_ctx = build_referenced_member_context(&c.ref_task_ids, existing_tasks, contracts);
            let mut prompt_lines = vec![
                format!("你是负责「{label}」({}) 的跨仓协同工程师，代码目录：`{}`。", domain_badge_cn(&dom), c.working_dir),
                format!("【整体需求目标】：{}", truncate_chars_safe(&run.user_goal, 400)),
                format!("【本成员核心任务】：{desc}"),
            ];
            if !c.images.is_empty() {
                prompt_lines.push(format!("【专属视觉参考图】：本成员附带了 {} 张样式/原型参考图，请严格以本成员附图样式完成页面布局、色彩与交互。", c.images.len()));
            }
            if !ref_ctx.is_empty() {
                prompt_lines.push(format!("【引用既有成员的提示词与产出参考】：\n{ref_ctx}"));
            }
            prompt_lines.push("{{interface_spec_section}}\n\n{{upstream_section}}\n\n{{contract_publish_section}}".to_string());

            let default_aid = resolve_agent_id_for_domain("", &dom, &preset_map, &agents);
            IncrementalTaskDraft {
                candidate_index: idx,
                selected: true,
                agent_id: default_aid,
                reason: "候选协同项目默认勾选".to_string(),
                title: format!("{label} · 协同改造"),
                description: desc,
                custom_prompt: prompt_lines.join("\n\n"),
                acceptance_criteria: default_acceptance_for_domain(&dom, &run.mode),
            }
        })
        .collect();

    let fallback = IncrementalPlanResult {
        analysis: String::new(),
        tasks: fallback_tasks.clone(),
        interface_spec_addition: String::new(),
    };

    if candidates.is_empty() {
        return fallback;
    }
    let Ok(config) = crate::host::load_config() else {
        return fallback;
    };

    let mut inspect_dirs: Vec<(String, String, String)> = Vec::new();
    for c in candidates {
        if !c.working_dir.trim().is_empty() {
            inspect_dirs.push((
                c.name.clone(),
                normalize_domain(&c.domain),
                c.working_dir.clone(),
            ));
        }
    }
    for t in existing_tasks {
        if !t.working_dir.trim().is_empty() {
            inspect_dirs.push((
                if t.project_name.trim().is_empty() {
                    t.title.clone()
                } else {
                    t.project_name.clone()
                },
                normalize_domain(&t.domain),
                t.working_dir.clone(),
            ));
        }
    }
    if let Some(rep) = reporter {
        if !run.lead_model.trim().is_empty() {
            rep.set_model(&run.lead_model);
        }
        rep.set_phase("scanning_repos", "正在扫描候选项目与现有仓库代码线索…");
    }
    let query_for_probe = format!("{} {}", truncate_chars_safe(&run.user_goal, 300), user_note);
    let code_evidence =
        collect_linked_projects_code_evidence(inspect_dirs.clone(), query_for_probe).await;
    let available_agents_desc = format_available_agents_desc(&agents);

    let existing_desc = if existing_tasks.is_empty() {
        "(none)".to_string()
    } else {
        existing_tasks
            .iter()
            .map(|t| {
                let desc_snip = if !t.custom_prompt.trim().is_empty() {
                    truncate_chars_safe(&t.custom_prompt, 240)
                } else {
                    truncate_chars_safe(&t.description, 200)
                };
                format!(
                    "- id=`{}` | [{} | {}] {} ({})\n  指令摘要: {}",
                    t.id, t.domain, t.status, t.title, t.working_dir, desc_snip
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    let mut all_images: Vec<TeamImage> = Vec::new();
    let cand_desc =
        candidates
            .iter()
            .enumerate()
            .map(|(idx, c)| {
                let ref_ctx =
                    build_referenced_member_context(&c.ref_task_ids, existing_tasks, contracts);
                let mut img_tag = String::from("0 张");
                if !c.images.is_empty() {
                    let start = all_images.len() + 1;
                    for im in &c.images {
                        if all_images.len() >= 8 {
                            break;
                        }
                        all_images.push(im.clone());
                    }
                    let end = all_images.len();
                    if end >= start {
                        img_tag = format!(
                            "{} 张（对应消息附图第 {}~{} 张）",
                            end - start + 1,
                            start,
                            end
                        );
                    }
                }
                format!(
                "- index={idx} | name=`{}` | domain=`{}` | dir=`{}` | 附图={} | 补充要求={}\n{}",
                c.name,
                normalize_domain(&c.domain),
                c.working_dir,
                img_tag,
                if c.notes.trim().is_empty() { "-" } else { c.notes.trim() },
                if ref_ctx.is_empty() {
                    "  (未显式指定引用成员)".to_string()
                } else {
                    format!("  重点引用的既有成员详情:\n{ref_ctx}")
                }
            )
            })
            .collect::<Vec<_>>()
            .join("\n\n");

    let contracts_summary = if contracts.is_empty() {
        "(none)".to_string()
    } else {
        contracts
            .iter()
            .take(6)
            .map(|c| {
                format!(
                    "- [{}] {}: {}",
                    c.domain,
                    c.title,
                    truncate_chars_safe(&c.schema_or_api, 400)
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    let prompt = format!(
        "You are the Lead Controller in an existing {} run. Your two core jobs are:\n\
1. Inspect the linked candidate & existing project code (read-only via `code_explore`/`grep`/`glob`/`read` when available; NEVER edit files) to analyze the user's requirement (`analysis`).\n\
2. Based on the requirement analysis, decide for each candidate whether it should be checked (`selected: true/false`), bind the best matching `agentId` from Available Agents, explain `reason`, and generate tailored task scope & ready-to-dispatch `customPrompt`.\n\
If a candidate references existing members, synthesize their conventions, API endpoints, files, and contracts into `customPrompt`.\n\
If a candidate has attached reference screenshot(s), analyze those specific image(s) concretely in `customPrompt`.\n\
Keep existing members untouched. Append `{{{{interface_spec_section}}}}\\n\\n{{{{upstream_section}}}}` near the end of `customPrompt`.\n\
Write text in the user's language. Output ONLY raw JSON (no markdown fences):\n\
{{\"analysis\":\"基于关联项目真实代码的需求分析（简明中文 Markdown）\",\"tasks\":[{{\"candidateIndex\":0,\"selected\":true,\"agentId\":\"id from Available Agents or empty\",\"reason\":\"为何勾选或不勾选该成员\",\"title\":\"<=28 chars\",\"description\":\"concise summary\",\"customPrompt\":\"complete detailed prompt ready for user editing\",\"acceptanceCriteria\":\"concise check\"}}],\"interfaceSpecAddition\":\"optional concise markdown addendum, else empty\"}}\n\n\
Goal: {}\n\
Plan: {}\n\
Current Interface Spec: {}\n\
Published Contracts:\n{}\n\
Existing Members:\n{}\n\
Candidate Project(s):\n{}\n\
Available Agents:\n{}\n\
Linked Project Code Evidence:\n{}\n\
User Note: {}",
        run.mode,
        truncate_chars_safe(&run.user_goal, 500),
        truncate_chars_safe(&run.execution_plan, 900),
        if run.interface_spec.trim().is_empty() {
            "(none yet)".to_string()
        } else {
            truncate_chars_safe(&run.interface_spec, 1400)
        },
        contracts_summary,
        existing_desc,
        cand_desc,
        available_agents_desc,
        code_evidence,
        if user_note.trim().is_empty() { "(none)" } else { user_note.trim() }
    );

    let mut readonly_prose: Option<String> = None;
    let mut parsed_inc: Option<LlmIncrementalOutput> = None;

    if !inspect_dirs.is_empty() && !cancel.is_some_and(CancellationToken::is_cancelled) {
        match run_lead_readonly_inspection_turn(
            host,
            &run.id,
            "inc_plan",
            &run.lead_model,
            &run.lead_agent_id,
            &inspect_dirs,
            current_working_dir,
            &prompt,
            &all_images,
            None,
            cancel,
            reporter,
        )
        .await
        {
            Ok(raw_ro) => {
                if let Ok(parsed) = parse_json_from_text::<LlmIncrementalOutput>(&raw_ro) {
                    parsed_inc = Some(parsed);
                } else {
                    if let Some(rep) = reporter {
                        rep.set_phase(
                            "structuring_json",
                            "源码勘察完成，正在整理新增成员勾选与专属提示词…",
                        );
                    }
                    readonly_prose = Some(truncate_chars_safe(&raw_ro, 4500));
                }
            }
            Err(e) => {
                if cancel.is_some_and(CancellationToken::is_cancelled) {
                    return fallback;
                }
                if e != "no_existing_local_project_dir" && e != "empty_readonly_turn_output" {
                    if let Some(rep) = reporter {
                        rep.set_phase(
                            "structuring_json",
                            format!("只读勘察阶段退出（{e}），正在基于代码证据整理规划…"),
                        );
                    }
                    tracing::warn!(
                        "[zap-agent-teams] plan_incremental_tasks read-only turn fell back: {e}"
                    );
                }
            }
        }
    }

    if parsed_inc.is_none() && !cancel.is_some_and(CancellationToken::is_cancelled) {
        if let Some(rep) = reporter {
            if readonly_prose.is_none() {
                rep.set_phase("structuring_json", "正在生成候选智能体勾选与专属提示词…");
            }
        }
        let prov_opt = (!run.lead_model.trim().is_empty()).then_some(run.lead_model.trim());
        let mut rt = zap_coding::CodingRuntimeConfig::from_config(
            &config,
            current_working_dir,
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
        let sid = format!("team-inc-plan-{}", uuid::Uuid::new_v4());
        if let Ok(Ok(provider)) =
            tokio::task::spawn_blocking(move || factory.build(&coding_cfg, Some(&sid))).await
        {
            let final_prompt = match readonly_prose {
                Some(findings) => format!(
                    "{prompt}\n\n[Read-Only Codebase Inspection Findings Already Collected]\n{findings}\n\nConvert the findings above into the EXACT required raw JSON object ONLY."
                ),
                None => prompt,
            };
            let lead_memory = build_lead_agent_memory_context(
                &run.lead_agent_id,
                &format!("{} {}", truncate_chars_safe(&run.user_goal, 400), user_note),
            )
            .await;
            let msgs = build_lead_messages(lead_memory, &final_prompt, &all_images);
            parsed_inc = match stream_aux_completion_with_retry_observed(
                &provider,
                &msgs,
                &options,
                180,
                2,
                "plan_incremental_tasks",
                cancel,
                reporter,
            )
            .await
            {
                Ok(raw) => parse_json_from_text::<LlmIncrementalOutput>(&raw).ok(),
                Err(e) => {
                    tracing::warn!("[zap-agent-teams] plan_incremental_tasks failed: {e}");
                    None
                }
            };
        }
    }

    match parsed_inc {
        Some(out) if !out.tasks.is_empty() => {
            let mut merged = Vec::with_capacity(candidates.len());
            for (idx, fb) in fallback_tasks.into_iter().enumerate() {
                if let Some(hit) = out
                    .tasks
                    .iter()
                    .find(|t| t.candidate_index == idx)
                    .or_else(|| out.tasks.get(idx))
                {
                    let raw_aid = hit.agent_id.trim();
                    let chosen_aid = if !raw_aid.is_empty()
                        && raw_aid != "none"
                        && agents.iter().any(|a| a.id == raw_aid)
                    {
                        raw_aid.to_string()
                    } else {
                        fb.agent_id
                    };
                    merged.push(IncrementalTaskDraft {
                        candidate_index: idx,
                        selected: hit.selected,
                        agent_id: chosen_aid,
                        reason: if hit.reason.trim().is_empty() {
                            if hit.selected {
                                "主控分析关联代码后判定该项目需参与本轮协同".to_string()
                            } else {
                                "主控分析关联代码后判定该项目暂不涉及".to_string()
                            }
                        } else {
                            hit.reason.trim().to_string()
                        },
                        title: if hit.title.trim().is_empty() {
                            fb.title
                        } else {
                            hit.title.trim().to_string()
                        },
                        description: if hit.description.trim().is_empty() {
                            fb.description
                        } else {
                            hit.description.trim().to_string()
                        },
                        custom_prompt: if hit.custom_prompt.trim().is_empty() {
                            fb.custom_prompt
                        } else {
                            hit.custom_prompt.trim().to_string()
                        },
                        acceptance_criteria: if hit.acceptance_criteria.trim().is_empty() {
                            fb.acceptance_criteria
                        } else {
                            hit.acceptance_criteria.trim().to_string()
                        },
                    });
                } else {
                    merged.push(fb);
                }
            }
            IncrementalPlanResult {
                analysis: out.analysis.trim().to_string(),
                tasks: merged,
                interface_spec_addition: out.interface_spec_addition.trim().to_string(),
            }
        }
        _ => fallback,
    }
}

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    let opt = Option::<T>::deserialize(deserializer)?;
    Ok(opt.unwrap_or_default())
}

#[derive(Debug, Clone, Default, serde::Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RevisionPlanMember {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) task_id: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) selected: bool,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) role_in_change: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) wave_order: usize,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) agent_id: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) instruction: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) reason: String,
}

#[derive(Debug, Clone, Default, serde::Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RevisionPlanNewMember {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) project_name: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) title: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) domain: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) agent_id: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) working_dir: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) wave_order: usize,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) instruction: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) reason: String,
}

#[derive(Debug, Clone, serde::Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RevisionPlanResult {
    pub(crate) cascading: bool,
    #[serde(default)]
    pub(crate) analysis: String,
    pub(crate) summary: String,
    #[serde(default)]
    pub(crate) interface_spec_addition: String,
    #[serde(default)]
    pub(crate) requires_sql: bool,
    #[serde(default)]
    pub(crate) members: Vec<RevisionPlanMember>,
    #[serde(default)]
    pub(crate) new_members: Vec<RevisionPlanNewMember>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RevisionPlanProjectHint {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) name: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) domain: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) working_dir: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) agent_id: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RevisionPlanDraftNewMember {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) domain: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) project_name: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) title: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) working_dir: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) agent_id: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) wave_order: usize,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(crate) instruction: String,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct RevisionPlanRequest {
    pub(crate) primary_task_id: Option<String>,
    pub(crate) instruction: String,
    pub(crate) images: Vec<TeamImage>,
    pub(crate) round_scope: String,
    pub(crate) requires_sql: bool,
    pub(crate) sql_note: String,
    pub(crate) sql_agent_id: String,
    pub(crate) separate_sql_member: bool,
    pub(crate) allow_new_members: bool,
    pub(crate) available_projects: Vec<RevisionPlanProjectHint>,
    pub(crate) member_image_hints: Vec<String>,
    pub(crate) draft_new_members: Vec<RevisionPlanDraftNewMember>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LlmRevisionPlanOutput {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    analysis: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    summary: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    interface_spec_addition: String,
    #[serde(default)]
    requires_sql: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    members: Vec<RevisionPlanMember>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    new_members: Vec<RevisionPlanNewMember>,
}

#[cfg(test)]
pub(crate) fn revision_implies_sql(instruction: &str) -> bool {
    let low = instruction.to_ascii_lowercase();
    low.contains("建表")
        || low.contains("改表")
        || low.contains("新表")
        || low.contains("加表")
        || low.contains("表结构")
        || low.contains("加字段")
        || low.contains("新增字段")
        || low.contains("增加字段")
        || low.contains("删字段")
        || low.contains("改字段")
        || low.contains("数据库")
        || low.contains("索引")
        || low.contains("外键")
        || low.contains("迁移")
        || low.contains("达梦")
        || low.contains("dm8")
        || low.contains("ddl")
        || low.contains("dml")
        || low.contains("sql")
        || low.contains("schema")
        || low.contains("dbo")
        || low.contains("alter table")
        || low.contains("create table")
        || low.contains("add column")
        || low.contains("insert into")
        || low.contains("配置表")
        || low.contains("字典表")
        || low.contains("数据表")
        || low.contains("初始化脚本")
        || low.contains("报表脚本")
        || low.contains("查询脚本")
        || low.contains("视图")
        || low.contains("存储过程")
        || low.contains("触发器")
}

/// 从模型回复中尽可能稳健地提取并解析 `LlmRevisionPlanOutput` JSON（兼容 Markdown 代码块、前后夹杂解释文本和 null 字段）。
fn parse_revision_plan_json(raw: &str) -> Result<LlmRevisionPlanOutput, String> {
    parse_json_from_text::<LlmRevisionPlanOutput>(raw)
}

fn match_existing_task_id<'a>(
    raw_id: &str,
    existing_tasks: &'a [TeamTask],
) -> Option<&'a TeamTask> {
    let clean = raw_id.trim();
    if clean.is_empty() {
        return None;
    }
    if let Some(exact) = existing_tasks.iter().find(|t| t.id == clean) {
        return Some(exact);
    }
    if let Some(ci) = existing_tasks
        .iter()
        .find(|t| t.id.eq_ignore_ascii_case(clean))
    {
        return Some(ci);
    }
    let short = clean.trim_start_matches('#');
    if short.len() >= 2 {
        let hits: Vec<&TeamTask> = existing_tasks
            .iter()
            .filter(|t| t.id.ends_with(short))
            .collect();
        if hits.len() == 1 {
            return Some(hits[0]);
        }
    }
    None
}

/// 严格校验并规整大模型返回的改单计划；不做关键词盲猜兜底，若模型结论本身矛盾或为空则返回明确错误以便重试或拦截。
fn validate_and_normalize_revision_plan(
    out: LlmRevisionPlanOutput,
    existing_tasks: &[TeamTask],
    req: &RevisionPlanRequest,
) -> Result<RevisionPlanResult, String> {
    let clean_inst = req.instruction.trim();
    let clean_sql_note = req.sql_note.trim();

    let mut matched_by_id: HashMap<String, RevisionPlanMember> = HashMap::new();
    for m in out.members {
        if let Some(task) = match_existing_task_id(&m.task_id, existing_tasks) {
            matched_by_id.entry(task.id.clone()).or_insert(m);
        }
    }

    let mut merged_members: Vec<RevisionPlanMember> = Vec::with_capacity(existing_tasks.len());
    for t in existing_tasks {
        if let Some(hit) = matched_by_id.remove(&t.id) {
            let selected = hit.selected;
            let role_in_change = if !selected {
                "unaffected".to_string()
            } else if hit.role_in_change.trim().is_empty()
                || hit.role_in_change.eq_ignore_ascii_case("unaffected")
            {
                if hit.wave_order == 2 {
                    "cascade".to_string()
                } else {
                    "primary".to_string()
                }
            } else {
                hit.role_in_change.trim().to_string()
            };
            let wave_order = if !selected {
                0
            } else if hit.wave_order == 1 || hit.wave_order == 2 {
                hit.wave_order
            } else if t.domain == "sql" || role_in_change == "primary" {
                1
            } else {
                2
            };
            let instruction = if !selected {
                String::new()
            } else if !hit.instruction.trim().is_empty() {
                hit.instruction.trim().to_string()
            } else if t.domain == "sql" && !clean_sql_note.is_empty() {
                clean_sql_note.to_string()
            } else {
                clean_inst.to_string()
            };
            let reason = if !hit.reason.trim().is_empty() {
                hit.reason.trim().to_string()
            } else if selected {
                "主控评估需参与本轮变更".to_string()
            } else {
                "当前改动暂不波及该成员".to_string()
            };
            merged_members.push(RevisionPlanMember {
                task_id: t.id.clone(),
                selected,
                role_in_change,
                wave_order,
                agent_id: hit.agent_id.trim().to_string(),
                instruction,
                reason,
            });
        } else {
            merged_members.push(RevisionPlanMember {
                task_id: t.id.clone(),
                selected: false,
                role_in_change: "unaffected".to_string(),
                wave_order: 0,
                agent_id: String::new(),
                instruction: String::new(),
                reason: "主控评估未波及该成员，保持原状".to_string(),
            });
        }
    }

    let existing_sql_ids: Vec<String> = existing_tasks
        .iter()
        .filter(|t| t.domain == "sql")
        .map(|t| t.id.clone())
        .collect();

    let mut normalized_new_members: Vec<RevisionPlanNewMember> = Vec::new();
    for mut nm in out.new_members {
        let dom = normalize_domain(if nm.domain.trim().is_empty() {
            "general"
        } else {
            nm.domain.trim()
        });
        nm.domain = dom;
        nm.project_name = nm.project_name.trim().to_string();
        nm.title = nm.title.trim().to_string();
        nm.agent_id = nm.agent_id.trim().to_string();
        nm.working_dir = nm.working_dir.trim().to_string();
        nm.instruction = nm.instruction.trim().to_string();
        nm.reason = nm.reason.trim().to_string();
        if nm.project_name.is_empty() && nm.title.is_empty() && nm.instruction.is_empty() {
            continue;
        }
        // 若已有 domain="sql" 成员而模型误将其放进 newMembers，则直接合并回已有 SQL 成员，避免重复建节点
        if nm.domain == "sql" && !existing_sql_ids.is_empty() {
            let any_existing_sql_selected = merged_members
                .iter()
                .any(|m| m.selected && existing_sql_ids.iter().any(|sid| sid == &m.task_id));
            if !any_existing_sql_selected {
                if let Some(sql_m) = merged_members
                    .iter_mut()
                    .find(|m| existing_sql_ids.iter().any(|sid| sid == &m.task_id))
                {
                    sql_m.selected = true;
                    sql_m.role_in_change = "primary".to_string();
                    sql_m.wave_order = 1;
                    sql_m.instruction = if !nm.instruction.is_empty() {
                        nm.instruction
                    } else if !clean_sql_note.is_empty() {
                        clean_sql_note.to_string()
                    } else {
                        clean_inst.to_string()
                    };
                    sql_m.reason = if !nm.reason.is_empty() {
                        nm.reason
                    } else {
                        "本轮涉及 SQL/DDL 变更，由现有 SQL 成员优先处理".to_string()
                    };
                }
            }
            continue;
        }
        if !req.allow_new_members {
            continue;
        }
        if nm.wave_order != 1 && nm.wave_order != 2 {
            nm.wave_order = if nm.domain == "sql" || nm.domain == "backend" {
                1
            } else {
                2
            };
        }
        if nm.instruction.is_empty() {
            nm.instruction = if nm.domain == "sql" && !clean_sql_note.is_empty() {
                clean_sql_note.to_string()
            } else {
                clean_inst.to_string()
            };
        }
        normalized_new_members.push(nm);
    }

    let selected_existing_count = merged_members.iter().filter(|m| m.selected).count();
    let total_selected = selected_existing_count + normalized_new_members.len();
    if total_selected == 0 {
        return Err("主控模型返回结果未选中任何现有成员或新增成员".to_string());
    }

    let requires_sql = out.requires_sql.unwrap_or(false)
        || req.requires_sql
        || !clean_sql_note.is_empty()
        || merged_members.iter().any(|m| {
            m.selected
                && existing_tasks
                    .iter()
                    .any(|t| t.id == m.task_id && t.domain == "sql")
        })
        || normalized_new_members.iter().any(|nm| nm.domain == "sql");

    // 严格一致性检验：若评估判定需要 SQL 且团队已有 SQL 成员，则必须选中该 SQL 成员（不允许出现 requiresSql=true 却漏掉已有 SQL 成员的矛盾结果）
    if requires_sql && !existing_sql_ids.is_empty() {
        let has_selected_sql = merged_members
            .iter()
            .any(|m| m.selected && existing_sql_ids.iter().any(|sid| sid == &m.task_id))
            || normalized_new_members.iter().any(|nm| nm.domain == "sql");
        if !has_selected_sql {
            return Err(format!(
                "评估结果自相矛盾：已判定涉及 SQL/DDL（requiresSql=true），但未选中已有 SQL 成员（{}）",
                existing_sql_ids.join(", ")
            ));
        }
    }

    // 保证至少有一位第 1 批成员
    let has_wave1 = merged_members
        .iter()
        .any(|m| m.selected && m.wave_order == 1)
        || normalized_new_members.iter().any(|nm| nm.wave_order == 1);
    if !has_wave1 {
        if let Some(first_sel) = merged_members.iter_mut().find(|m| m.selected) {
            first_sel.wave_order = 1;
            first_sel.role_in_change = "primary".to_string();
        } else if let Some(first_new) = normalized_new_members.first_mut() {
            first_new.wave_order = 1;
        }
    }

    let cascading = total_selected > 1;
    let summary = if !out.summary.trim().is_empty() {
        out.summary.trim().to_string()
    } else {
        let mut names: Vec<String> = merged_members
            .iter()
            .filter(|m| m.selected)
            .filter_map(|m| {
                existing_tasks.iter().find(|t| t.id == m.task_id).map(|t| {
                    if t.project_name.trim().is_empty() {
                        t.title.clone()
                    } else {
                        t.project_name.clone()
                    }
                })
            })
            .collect();
        for nm in &normalized_new_members {
            names.push(if nm.project_name.is_empty() {
                nm.title.clone()
            } else {
                nm.project_name.clone()
            });
        }
        format!(
            "主控评估本轮涉及 {} 位成员（{}）。",
            total_selected,
            names.join("、")
        )
    };

    let analysis = if !out.analysis.trim().is_empty() {
        out.analysis.trim().to_string()
    } else {
        summary.clone()
    };

    Ok(RevisionPlanResult {
        cascading,
        analysis,
        summary,
        interface_spec_addition: out.interface_spec_addition.trim().to_string(),
        requires_sql,
        members: merged_members,
        new_members: normalized_new_members,
    })
}

/// 由主控（Lead）大模型先以严格只读模式查阅关联项目真实源码分析用户需求，再精准勾选对应智能体：
/// 绝不静默降级为关键词兜底规则；若主控模型不可用、超时或连续两次无法产出有效结构化方案，直接返回明确错误阻断下一步。
pub(crate) async fn plan_revision_impact(
    host: &Arc<dyn TeamHost>,
    run: &TeamRun,
    existing_tasks: &[TeamTask],
    contracts: &[TeamContract],
    current_round: Option<&TeamRound>,
    req: &RevisionPlanRequest,
    current_working_dir: &Path,
) -> Result<RevisionPlanResult, String> {
    plan_revision_impact_observed(
        host,
        run,
        existing_tasks,
        contracts,
        current_round,
        req,
        current_working_dir,
        None,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn plan_revision_impact_observed(
    host: &Arc<dyn TeamHost>,
    run: &TeamRun,
    existing_tasks: &[TeamTask],
    contracts: &[TeamContract],
    current_round: Option<&TeamRound>,
    req: &RevisionPlanRequest,
    current_working_dir: &Path,
    cancel: Option<&CancellationToken>,
    reporter: Option<&LeadAnalysisReporter>,
) -> Result<RevisionPlanResult, String> {
    if existing_tasks.is_empty() {
        return Err("当前任务单尚无成员，无法由主控进行评估分配".to_string());
    }
    let clean_inst = req.instruction.trim();
    let clean_sql_note = req.sql_note.trim();
    if clean_inst.is_empty() && clean_sql_note.is_empty() && req.images.is_empty() {
        return Err("请先输入本轮需求或上传参考图，再发起主控智能评估".to_string());
    }
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err("已手动停止主控分析".to_string());
    }

    let config =
        crate::host::load_config().map_err(|e| format!("主控评估失败：无法读取模型配置（{e}）"))?;

    let model_label = if run.lead_model.trim().is_empty() {
        "默认主控模型".to_string()
    } else {
        run.lead_model.trim().to_string()
    };

    if let Some(rep) = reporter {
        if !run.lead_model.trim().is_empty() {
            rep.set_model(&run.lead_model);
        }
        rep.set_phase("scanning_repos", "正在快速扫描本单关联项目目录与代码线索…");
    }

    // 本任务单权威绑定项目列表 = 新建时绑定的全部项目 ∪ 当前任务单已有成员目录：
    // 无论是原地返工还是开启新一期，主控勘察与派新智能体始终严格围绕本单绑定项目工作，不丢新建绑定项目，也不混入无关全局仓库。
    let run_bound_projects = merge_bound_projects(&run.bound_projects, existing_tasks);
    let mut inspect_dirs: Vec<(String, String, String)> = Vec::new();
    for bp in &run_bound_projects {
        if !bp.working_dir.trim().is_empty() {
            inspect_dirs.push((
                bp.name.clone(),
                normalize_domain(&bp.domain),
                bp.working_dir.clone(),
            ));
        }
    }
    for nm in &req.draft_new_members {
        if !nm.working_dir.trim().is_empty() {
            inspect_dirs.push((
                if nm.project_name.trim().is_empty() {
                    nm.title.clone()
                } else {
                    nm.project_name.clone()
                },
                normalize_domain(&nm.domain),
                nm.working_dir.clone(),
            ));
        }
    }
    // 兼容历史旧任务单（run.bound_projects 为空）：补充前端显式传来的本单关联项目
    if run.bound_projects.is_empty() {
        for p in &req.available_projects {
            if !p.working_dir.trim().is_empty() {
                inspect_dirs.push((
                    p.name.clone(),
                    normalize_domain(&p.domain),
                    p.working_dir.clone(),
                ));
            }
        }
    }
    let probe_query = format!(
        "{} {} {}",
        clean_inst,
        clean_sql_note,
        truncate_chars_safe(&run.user_goal, 240)
    );
    let linked_code_evidence =
        collect_linked_projects_code_evidence(inspect_dirs.clone(), probe_query).await;

    let members_desc = existing_tasks
        .iter()
        .map(|t| {
            let files = if t.touched_files.is_empty() {
                "-".to_string()
            } else {
                t.touched_files.iter().take(8).cloned().collect::<Vec<_>>().join(", ")
            };
            let deps = if t.depends_on.is_empty() {
                "-".to_string()
            } else {
                t.depends_on.join(", ")
            };
            format!(
                "- taskId=`{}` | domain=`{}` | agentId=`{}` | wave={} | status=`{}` | name=`{}` | title=`{}` | dir=`{}` | dependsOn=[{}] | touchedFiles=[{}] | excerpt={}",
                t.id,
                t.domain,
                t.agent_id,
                t.wave,
                t.status,
                t.project_name,
                t.title,
                t.working_dir,
                deps,
                files,
                truncate_chars_safe(&t.last_output_excerpt, 420)
            )
        })
        .collect::<Vec<_>>()
        .join("\n");

    let contracts_desc = if contracts.is_empty() {
        "(none)".to_string()
    } else {
        contracts
            .iter()
            .take(8)
            .map(|c| {
                format!(
                    "- [{} | from={}] {}: {}",
                    c.domain,
                    c.from_task_id,
                    c.title,
                    truncate_chars_safe(&c.schema_or_api, 450)
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    let current_round_no = run.current_round_no.max(1);
    let round_scope_desc = match req.round_scope.trim() {
        "rework_current" => format!(
            "原地返工第 {} 期（针对第 {} 期刚产出的成果进行修正，不新增期数）",
            current_round_no, current_round_no
        ),
        "new_round" => format!(
            "开启第 {} 期新一期增量迭代（基于前 {} 期成果继续演进）",
            current_round_no.saturating_add(1),
            current_round_no
        ),
        _ => format!("当前处于第 {} 期", current_round_no),
    };

    let round_context_desc = if req.round_scope.trim() == "new_round" {
        let mut lines = vec![format!(
            "- Starting NEW incremental Round {} (prior Round 1..{} DDL/menu/seed SQL are ALREADY deployed and MUST NOT be repeated in Round {}).",
            current_round_no.saturating_add(1),
            current_round_no,
            current_round_no.saturating_add(1)
        )];
        if let Some(rd) = current_round {
            lines.push(format!(
                "- Prior Round {} summary (reference only): title=`{}` | requirement={}",
                rd.round_no,
                rd.title,
                truncate_chars_safe(&rd.requirement, 300)
            ));
        }
        lines.join("\n")
    } else if let Some(rd) = current_round {
        let mut lines = vec![format!(
            "- Round {}: title=`{}` | status=`{}` | requirement={}",
            rd.round_no,
            rd.title,
            rd.status,
            truncate_chars_safe(&rd.requirement, 400)
        )];
        if !rd.delivery_sql.trim().is_empty() {
            lines.push(format!(
                "- Round {} Delivered SQL:\n{}",
                rd.round_no,
                truncate_chars_safe(&rd.delivery_sql, 1200)
            ));
        }
        lines.join("\n")
    } else if !run.delivery_sql.trim().is_empty() {
        format!(
            "- Existing Delivered SQL:\n{}",
            truncate_chars_safe(&run.delivery_sql, 1200)
        )
    } else if !run.sql_schema_draft.trim().is_empty() {
        format!(
            "- Existing SQL Schema Draft:\n{}",
            truncate_chars_safe(&run.sql_schema_draft, 800)
        )
    } else {
        "(none)".to_string()
    };

    let existing_sql_tasks: Vec<&TeamTask> = existing_tasks
        .iter()
        .filter(|t| t.domain == "sql")
        .collect();
    let agents = zap_neural_memory::list_neural_agents().unwrap_or_default();
    let sql_agent_id = req.sql_agent_id.trim();
    let sql_agent_label = agents
        .iter()
        .find(|a| a.id == sql_agent_id)
        .map(|a| format!("{} (agentId=`{}`)", a.label, a.id))
        .unwrap_or_else(|| {
            if sql_agent_id.is_empty() || sql_agent_id == "none" {
                "(none)".to_string()
            } else {
                format!("agentId=`{sql_agent_id}`")
            }
        });

    let sql_policy_desc = if !existing_sql_tasks.is_empty() {
        let sql_list = existing_sql_tasks
            .iter()
            .map(|t| {
                format!(
                    "taskId=`{}` ({})",
                    t.id,
                    if t.project_name.is_empty() {
                        &t.title
                    } else {
                        &t.project_name
                    }
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "- Existing SQL member(s) ALREADY present in this team: {sql_list}.\n\
             - ANY request involving SQL / DDL / DML / schema qualification (e.g. `dbo.` prefix) / table/column/index/view/query/seed scripts MUST select the existing SQL member (`selected: true`, `waveOrder: 1`) and put the SQL revision instruction on it. NEVER assign SQL/DDL edits to backend, and NEVER create a duplicate SQL member in `newMembers`.\n\
             - For `new_round`, explicitly instruct the SQL member to emit ONLY incremental SQL for the new round and NEVER repeat table-creation/menu SQL from prior rounds. For `rework_current`, explicitly instruct the SQL member to fix only the problematic SQL in the current round while preserving unaffected current-round SQL."
        )
    } else if req.allow_new_members && req.separate_sql_member {
        format!(
            "- NO existing `domain=\"sql\"` member in this team yet. Preferred SQL specialist agent: {sql_agent_label}.\n\
             - If this request requires SQL / DDL / schema / query / seed scripts, set `requiresSql: true` and propose ONE independent new member in `newMembers` with `domain: \"sql\"`, `waveOrder: 1`, `agentId: \"{}\"` — NEVER merge SQL/DDL scripts into backend.",
            if sql_agent_id.is_empty() || sql_agent_id == "none" { "" } else { sql_agent_id }
        )
    } else {
        "- No existing `domain=\"sql\"` member in this team.".to_string()
    };

    let forced_sql_desc = if req.requires_sql || !clean_sql_note.is_empty() {
        format!(
            "- User explicitly indicated SQL/DB work is required (requiresSql={}).{}",
            req.requires_sql,
            if clean_sql_note.is_empty() {
                String::new()
            } else {
                format!(" SQL Note: {clean_sql_note}")
            }
        )
    } else {
        "- User did NOT manually force SQL checkbox; determine `requiresSql` accurately from the actual request semantics.".to_string()
    };

    let available_agents_desc = if agents.is_empty() {
        "(none)".to_string()
    } else {
        agents
            .iter()
            .map(|a| format!("{} (`{}`)", a.label, a.id))
            .collect::<Vec<_>>()
            .join("、")
    };

    // 给主控的可选项目严格以本单绑定项目为主（包含新建时绑定但之前未派成员的项目），历史旧单再补充前端传来的候选
    let mut prompt_projects: Vec<(String, String, String, String)> = Vec::new();
    let mut seen_proj_dirs = std::collections::HashSet::new();
    for bp in &run_bound_projects {
        let key = clean_path_str(&bp.working_dir).to_ascii_lowercase();
        if !key.is_empty() && seen_proj_dirs.insert(key) {
            prompt_projects.push((
                bp.name.clone(),
                bp.domain.clone(),
                bp.working_dir.clone(),
                bp.agent_id.clone(),
            ));
        }
    }
    if run.bound_projects.is_empty() {
        for p in &req.available_projects {
            let key = clean_path_str(&p.working_dir).to_ascii_lowercase();
            if !key.is_empty() && seen_proj_dirs.insert(key) {
                prompt_projects.push((
                    p.name.clone(),
                    p.domain.clone(),
                    p.working_dir.clone(),
                    p.agent_id.clone(),
                ));
            }
        }
    }
    let available_projects_desc = if prompt_projects.is_empty() {
        "(none)".to_string()
    } else {
        prompt_projects
            .iter()
            .take(12)
            .map(|(name, domain, dir, aid)| {
                format!("- name=`{name}` | domain=`{domain}` | dir=`{dir}` | agentId=`{aid}`")
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    let extra_hints_desc = {
        let mut extras = Vec::new();
        if !req.member_image_hints.is_empty() {
            extras.push(format!(
                "Member-specific attached design images: {}",
                req.member_image_hints.join("、")
            ));
        }
        if !req.draft_new_members.is_empty() {
            let list = req
                .draft_new_members
                .iter()
                .enumerate()
                .map(|(i, nm)| {
                    format!(
                        "{}. [{}] {} (dir=`{}` | agent=`{}` | wave={}) {}",
                        i + 1,
                        nm.domain,
                        if nm.project_name.is_empty() {
                            &nm.title
                        } else {
                            &nm.project_name
                        },
                        nm.working_dir,
                        nm.agent_id,
                        nm.wave_order,
                        truncate_chars_safe(&nm.instruction, 120)
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            extras.push(format!("Pre-drafted new members by user:\n{list}"));
        }
        if extras.is_empty() {
            "(none)".to_string()
        } else {
            extras.join("\n")
        }
    };

    let anchor_hint = req
        .primary_task_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("(unspecified - determine strictly from request semantics)");

    let prompt = format!(
        "You are the Lead Controller evaluating a change/rework/next-round request on an existing multi-agent team run.\n\
Your TWO core jobs are:\n\
1. First inspect the linked project code (using read-only tools `code_explore`/`grep`/`glob`/`read` across the associated directories when available; NEVER edit files) to accurately analyze the user's requirement against the REAL codebase (`analysis`).\n\
2. Strictly based on that codebase analysis, check/select (`selected: true`) ONLY the team members/agents whose repository code, SQL scripts, or deliverables ACTUALLY need to change (set unaffected members to `selected: false`), and confirm/recommend the best matching `agentId` from Available Neural Agents.\n\
\n\
Decision Rules:\n\
1. Minimal & Accurate Scope: Select ONLY members whose repository code, SQL scripts, or deliverables ACTUALLY need to change. Every unaffected member MUST have `selected: false`, `roleInChange: \"unaffected\"`, `waveOrder: 0`, `instruction: \"\"`.\n\
2. Pure SQL / DDL / Schema Prefix / Formatting Changes: If the request ONLY edits SQL/DDL scripts (for example: adding schema qualifier `dbo.` before table names in DDL, fixing SQL syntax/comments/indexes/idempotency, or adjusting seed/report SQL) WITHOUT changing logical table/column names used by code, API endpoints, DTO fields, or UI behavior, then:\n\
   - Set `cascading: false` and `requiresSql: true`.\n\
   - Select ONLY the SQL member (`waveOrder: 1`, `roleInChange: \"primary\"`).\n\
   - Set backend, frontend, mobile, and qa members to `selected: false` unless the request explicitly asks to change application code too.\n\
3. Pure Single-Repo Internal Changes: If the change is purely internal to one repo (e.g., frontend styling/countdown/UI copy, backend internal logic without API contract change), set `cascading: false`, `requiresSql: false`, and select ONLY that single member.\n\
4. Cross-Layer / Contract Changes: ONLY when the request alters business table/column names or types consumed by code, API routes, request/response fields, or cross-end interactions, set `cascading: true`: assign upstream source (`sql` and/or `backend`) `roleInChange: \"primary\"`, `waveOrder: 1`, and assign ONLY the actually affected consumer repos (`frontend`/`mobile`/`qa`) `roleInChange: \"cascade\"`, `waveOrder: 2`.\n\
5. SQL Member Policy:\n\
{sql_policy_desc}\n\
{forced_sql_desc}\n\
6. New Members (`newMembers`): Only return items in `newMembers` when a genuinely missing repository/role is needed (and `allowNewMembers` is `{allow_new}`). When adding a new member, you MUST pick strictly from `Bound Projects of This Run` below (projects bound when this run was created) unless it is a pure read-only SQL member (`domain: \"sql\"`). NEVER invent unrelated external repositories. Otherwise return `\"newMembers\": []`.\n\
7. Output Format (STRICT):\n\
   - Include EVERY existing `taskId` verbatim in `members`.\n\
   - Write `analysis` (concise Chinese Markdown citing real files/modules/tables/endpoints inspected in the linked projects), `summary` (1-2 sentence conclusion), `instruction`, and `reason` in concise Chinese.\n\
   - For each member, put its matched `agentId` from Available Neural Agents (keep current `agentId` if already appropriate, or `\"\"` if unchanged).\n\
   - NEVER use JSON `null` for any field; use `\"\"`, `0`, `false`, or `[]`.\n\
   - Do NOT repeat system rules inside member `instruction`.\n\
   - Output ONLY raw JSON (no markdown fences, no commentary):\n\
{{\"cascading\":false,\"requiresSql\":false,\"analysis\":\"基于关联项目真实代码的需求分析与影响点定位（简明中文 Markdown）\",\"summary\":\"1-2句中文评估结论\",\"interfaceSpecAddition\":\"\",\"members\":[{{\"taskId\":\"...\",\"selected\":true,\"roleInChange\":\"primary\",\"waveOrder\":1,\"agentId\":\"...\",\"instruction\":\"发给该成员的具体中文执行指令\",\"reason\":\"简短说明为何勾选或不勾选\"}}],\"newMembers\":[]}}\n\
\n\
Run Goal: {run_goal}\n\
Round Mode: {round_scope_desc}\n\
Current Round & SQL Context:\n{round_context_desc}\n\
Current Interface Spec: {iface_spec}\n\
Published Contracts:\n{contracts_desc}\n\
Team Members:\n{members_desc}\n\
Linked Project Code Evidence:\n{linked_code_evidence}\n\
Available Neural Agents: {available_agents_desc}\n\
Bound Projects of This Run (authoritative project scope for this task):\n{available_projects_desc}\n\
Extra Context:\n{extra_hints_desc}\n\
Primary Anchor TaskId: {anchor_hint}\n\
User Change Request:\n{user_request}",
        sql_policy_desc = sql_policy_desc,
        forced_sql_desc = forced_sql_desc,
        allow_new = req.allow_new_members,
        run_goal = truncate_chars_safe(&run.user_goal, 400),
        round_scope_desc = round_scope_desc,
        round_context_desc = round_context_desc,
        iface_spec = truncate_chars_safe(&run.interface_spec, 1200),
        contracts_desc = contracts_desc,
        members_desc = members_desc,
        linked_code_evidence = linked_code_evidence,
        available_agents_desc = available_agents_desc,
        available_projects_desc = available_projects_desc,
        extra_hints_desc = extra_hints_desc,
        anchor_hint = anchor_hint,
        user_request = if clean_inst.is_empty() {
            "(见附图或 SQL 补充说明)"
        } else {
            clean_inst
        },
    );

    let sanitize_member_agents = |mut plan: RevisionPlanResult| -> RevisionPlanResult {
        for m in &mut plan.members {
            let aid = m.agent_id.trim();
            if aid.is_empty() || aid == "none" || !agents.iter().any(|a| a.id == aid) {
                m.agent_id.clear();
            }
        }
        plan
    };

    // 第 1 优先：通过主控专属只读工具会话查阅关联项目源码，不设硬墙钟超时（靠轮数上限 + 内核滑动静默保护 + 可随时取消）
    let mut readonly_prose_findings: Option<String> = None;
    let mut readonly_err_note: Option<String> = None;
    if !inspect_dirs.is_empty() {
        match run_lead_readonly_inspection_turn(
            host,
            &run.id,
            "rev_plan",
            &run.lead_model,
            &run.lead_agent_id,
            &inspect_dirs,
            current_working_dir,
            &prompt,
            &req.images,
            None,
            cancel,
            reporter,
        )
        .await
        {
            Ok(raw_ro) => {
                match parse_revision_plan_json(&raw_ro).and_then(|parsed| {
                    validate_and_normalize_revision_plan(parsed, existing_tasks, req)
                }) {
                    Ok(plan) => return Ok(sanitize_member_agents(plan)),
                    Err(err) => {
                        if let Some(rep) = reporter {
                            rep.set_phase(
                                "structuring_json",
                                "只读源码勘察完成，正在将勘察结论转为标准结构化方案…",
                            );
                        }
                        tracing::info!(
                            "[zap-agent-teams] plan_revision_impact read-only turn needs structured extraction ({err}, len={})",
                            raw_ro.len()
                        );
                        readonly_prose_findings = Some(truncate_chars_safe(&raw_ro, 5000));
                        readonly_err_note = Some(err);
                    }
                }
            }
            Err(e) => {
                if cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err("已手动停止主控分析".to_string());
                }
                if e != "no_existing_local_project_dir" && e != "empty_readonly_turn_output" {
                    if let Some(rep) = reporter {
                        rep.set_phase(
                            "structuring_json",
                            format!("只读勘察阶段退出（{e}），正在基于代码证据直接生成结构化评估…"),
                        );
                    }
                    tracing::warn!(
                        "[zap-agent-teams] plan_revision_impact read-only turn fell back to aux call: {e}"
                    );
                }
            }
        }
    }

    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err("已手动停止主控分析".to_string());
    }
    if let Some(rep) = reporter {
        if readonly_prose_findings.is_none() {
            rep.set_phase("structuring_json", "正在生成结构化影响评估与成员指令…");
        }
    }

    let prov_opt = (!run.lead_model.trim().is_empty()).then_some(run.lead_model.trim());
    let mut rt = zap_coding::CodingRuntimeConfig::from_config(
        &config,
        current_working_dir,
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
    let sid = format!("team-rev-plan-{}", uuid::Uuid::new_v4());
    let provider = tokio::task::spawn_blocking(move || factory.build(&coding_cfg, Some(&sid)))
        .await
        .map_err(|e| format!("主控评估失败：初始化模型线程异常（{e}）"))?
        .map_err(|e| format!("主控评估失败：无法初始化主控模型「{model_label}」（{e}）"))?;

    let prompt_for_aux = match readonly_prose_findings {
        Some(findings) => format!(
            "{prompt}\n\n[Read-Only Codebase Inspection Findings Already Collected]\n{findings}\n\nPrevious structural check issue: {}\nConvert the codebase findings above into the EXACT required raw JSON object ONLY (no markdown fences, no null values).",
            readonly_err_note.unwrap_or_default()
        ),
        None => prompt,
    };

    let lead_memory = build_lead_agent_memory_context(
        &run.lead_agent_id,
        &format!(
            "{} {}",
            truncate_chars_safe(&run.user_goal, 400),
            clean_inst
        ),
    )
    .await;
    let base_msgs = build_lead_messages(lead_memory, &prompt_for_aux, &req.images);

    let call_once = |msgs: Vec<Message>, timeout_secs: u64, tag: &'static str| {
        let provider = provider.clone();
        let options = options.clone();
        let cancel_opt = cancel.cloned();
        let rep_opt = reporter.cloned();
        async move {
            stream_aux_completion_with_retry_observed(
                &provider,
                &msgs,
                &options,
                timeout_secs,
                2,
                tag,
                cancel_opt.as_ref(),
                rep_opt.as_ref(),
            )
            .await
        }
    };

    // 第 1 次结构化提取/评估（瞬断自动重连，单次长超时不再盲目重复重试）
    let raw1 = call_once(base_msgs.clone(), 180, "plan_revision_impact#1")
        .await
        .map_err(|e| {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return "已手动停止主控分析".to_string();
            }
            tracing::warn!("[zap-agent-teams] plan_revision_impact attempt 1 failed: {e}");
            format!("鲸鱼管家大模型评估失败（{model_label}）：{e}")
        })?;

    let first_err = match parse_revision_plan_json(&raw1)
        .and_then(|parsed| validate_and_normalize_revision_plan(parsed, existing_tasks, req))
    {
        Ok(plan) => return Ok(sanitize_member_agents(plan)),
        Err(err) => {
            tracing::warn!(
                "[zap-agent-teams] plan_revision_impact attempt 1 invalid output ({err}), raw_len={}, snippet={}",
                raw1.len(),
                truncate_chars_safe(&raw1, 300)
            );
            err
        }
    };

    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err("已手动停止主控分析".to_string());
    }
    if let Some(rep) = reporter {
        rep.set_phase(
            "structuring_json",
            format!("首次结构化校验未通过（{first_err}），正在自动纠偏重生成…"),
        );
    }

    // 仅针对格式/自洽性问题自动纠偏重试 1 次，避免偶发格式漂移
    let mut retry_msgs = base_msgs;
    retry_msgs.push(Message::assistant(
        truncate_chars_safe(&raw1, 2000),
        Vec::new(),
    ));
    retry_msgs.push(Message::user(format!(
        "你上一条回复未通过结构校验（原因：{first_err}）。\n\
请严格按要求重新输出**唯一一个合法的纯 JSON 对象**（禁止 Markdown 代码块、禁止解释文字、禁止任何 null 值，并确保每个现有 taskId 完整列出且选中成员与 requiresSql 逻辑自洽）。"
    )));

    let raw2 = call_once(retry_msgs, 150, "plan_revision_impact#2")
        .await
        .map_err(|e| {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return "已手动停止主控分析".to_string();
            }
            tracing::warn!("[zap-agent-teams] plan_revision_impact retry failed: {e}");
            format!("鲸鱼管家大模型评估失败（首次输出校验未通过：{first_err}；自动重试失败：{e}）")
        })?;

    parse_revision_plan_json(&raw2)
        .and_then(|parsed| validate_and_normalize_revision_plan(parsed, existing_tasks, req))
        .map(sanitize_member_agents)
        .map_err(|err2| {
            tracing::warn!(
                "[zap-agent-teams] plan_revision_impact retry invalid output ({err2}), raw_len={}, snippet={}",
                raw2.len(),
                truncate_chars_safe(&raw2, 300)
            );
            format!(
                "鲸鱼管家大模型评估未能生成有效方案（{err2}），已中止分配以避免误派，请重试或检查主控模型「{model_label}」"
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::{HostModelInfo, TeamHost};
    use std::path::PathBuf;
    use tokio_util::sync::CancellationToken;

    struct DummyHost;

    #[async_trait::async_trait]
    impl TeamHost for DummyHost {
        async fn current_working_dir(&self) -> PathBuf {
            PathBuf::from("/workspace")
        }

        fn list_projects(&self) -> Vec<HostProjectInfo> {
            Vec::new()
        }

        fn hash_path(&self, path: &Path) -> String {
            format!("hash_{}", path.to_string_lossy().len())
        }

        fn list_models(&self) -> (String, Vec<HostModelInfo>) {
            ("gpt-5".to_string(), Vec::new())
        }

        async fn run_child_turn(
            &self,
            _req: crate::host::HostChildTurnRequest,
            _cancel: CancellationToken,
        ) -> Result<(String, Vec<String>), String> {
            Ok((String::new(), Vec::new()))
        }
    }

    fn test_agents() -> Vec<NeuralAgent> {
        vec![
            NeuralAgent {
                id: "xiaoli".into(),
                icon: "🎓".into(),
                name: "学渣".into(),
                label: "🎓 学渣".into(),
                color: "#14b8a6".into(),
                hint: String::new(),
                system_prompt: String::new(),
            },
            NeuralAgent {
                id: "backend".into(),
                icon: "⚙".into(),
                name: "后端大白".into(),
                label: "⚙ 后端大白".into(),
                color: "#eab308".into(),
                hint: String::new(),
                system_prompt: String::new(),
            },
            NeuralAgent {
                id: "frontend".into(),
                icon: "🎨".into(),
                name: "前端小白".into(),
                label: "🎨 前端小白".into(),
                color: "#ec4899".into(),
                hint: String::new(),
                system_prompt: String::new(),
            },
        ]
    }

    #[test]
    fn custom_project_without_agent_falls_back_to_domain_agent_and_skips_unrelated_first_agent() {
        let agents = test_agents();
        assert_eq!(
            guess_agent_for_domain("frontend", &agents),
            Some("frontend".into())
        );
        assert_eq!(guess_agent_for_domain("qa", &agents), None);

        let custom_projects = vec![
            TeamProjectPreset {
                id: "prj-fe".into(),
                name: "GMZ".into(),
                domain: "frontend".into(),
                working_dir: "D:/GMZ".into(),
                agent_id: "none".into(),
                avatar_id: "frontend_artist".into(),
                model: String::new(),
                notes: String::new(),
                sort_order: 0,
                updated_at: String::new(),
            },
            TeamProjectPreset {
                id: "prj-qa".into(),
                name: "QA".into(),
                domain: "qa".into(),
                working_dir: "D:/QA".into(),
                agent_id: "none".into(),
                avatar_id: "qa_detective".into(),
                model: String::new(),
                notes: String::new(),
                sort_order: 1,
                updated_at: String::new(),
            },
        ];
        let raw_tasks = vec![
            LlmPlannedTask {
                key: "t1".into(),
                project_id: "prj-fe".into(),
                domain: "frontend".into(),
                agent_id: String::new(),
                selected: true,
                reason: String::new(),
                title: "GMZ".into(),
                description: "前端任务".into(),
                acceptance_criteria: String::new(),
                depends_on: Vec::new(),
            },
            LlmPlannedTask {
                key: "t2".into(),
                project_id: "prj-qa".into(),
                domain: "qa".into(),
                agent_id: String::new(),
                selected: true,
                reason: String::new(),
                title: "QA".into(),
                description: "验收".into(),
                acceptance_criteria: String::new(),
                depends_on: Vec::new(),
            },
        ];

        let tasks = materialize_planned_tasks(
            &DummyHost,
            "run_1",
            "测试",
            "pipeline",
            "gpt-5",
            Path::new("/workspace"),
            raw_tasks,
            &custom_projects,
            &[],
            &agents,
            &[],
            None,
        );
        assert_eq!(tasks[0].agent_id, "frontend");
        assert_eq!(tasks[0].agent_label, "🎨 前端小白");
        assert_eq!(tasks[1].agent_id, "none");
    }

    fn sample_revision_tasks() -> Vec<TeamTask> {
        let now = now_ts();
        let make = |id: &str, domain: &str, name: &str, title: &str| TeamTask {
            id: id.into(),
            run_id: "run_rev".into(),
            domain: domain.into(),
            project_name: name.into(),
            title: title.into(),
            description: title.into(),
            acceptance_criteria: String::new(),
            working_dir: format!("D:/work/{name}"),
            depends_on: Vec::new(),
            wave: 1,
            sort_order: 0,
            project_slot_id: String::new(),
            avatar_id: String::new(),
            agent_id: "none".into(),
            agent_label: String::new(),
            model: String::new(),
            session_id: String::new(),
            project_hash: String::new(),
            custom_prompt: String::new(),
            images: Vec::new(),
            revision_note: String::new(),
            status: "completed".into(),
            attempt: 1,
            attempt_id: String::new(),
            repair_count: 0,
            contract_summary: String::new(),
            last_output_excerpt: String::new(),
            verify_verdict: "passed".into(),
            verify_feedback: String::new(),
            touched_files: Vec::new(),
            round_touched_files: Vec::new(),
            delivered_sql: String::new(),
            rework_sql: String::new(),
            round_duration_secs: 0,
            active_started_at: String::new(),
            started_at: now.clone(),
            finished_at: now.clone(),
            updated_at: now.clone(),
        };
        vec![
            make("tsk-sql-n0", "sql", "SQL增量脚本", "数据库增量脚本"),
            make("tsk-be-87bb8", "backend", "JAVA", "后端服务"),
            make("tsk-fe-6e3aa", "frontend", "html", "前端界面"),
        ]
    }

    #[test]
    fn parse_revision_plan_json_handles_nulls_markdown_fences_and_prose() {
        let raw = "以下是评估结论（仅改 SQL，不影响前后端）：\n```json\n{\n  \"cascading\": false,\n  \"requiresSql\": true,\n  \"summary\": \"仅需为第 3 期 DDL 表名前补充 dbo. 架构前缀，不涉及前后端代码修改。\",\n  \"interfaceSpecAddition\": null,\n  \"members\": [\n    {\"taskId\": \"tsk-sql-n0\", \"selected\": true, \"roleInChange\": \"primary\", \"waveOrder\": 1, \"instruction\": \"为刚刚产出的 DDL 语句表名前统一加上 dbo. 架构前缀\", \"reason\": \"DDL 脚本由该 SQL 成员负责\"},\n    {\"taskId\": \"tsk-be-87bb8\", \"selected\": false, \"roleInChange\": \"unaffected\", \"waveOrder\": null, \"instruction\": null, \"reason\": \"不涉及后端逻辑\"},\n    {\"taskId\": \"tsk-fe-6e3aa\", \"selected\": false, \"roleInChange\": null, \"waveOrder\": null, \"instruction\": null, \"reason\": null}\n  ],\n  \"newMembers\": null\n}\n```";
        let parsed =
            parse_revision_plan_json(raw).expect("should parse null-containing fenced JSON");
        let tasks = sample_revision_tasks();
        let req = RevisionPlanRequest {
            instruction: "吧刚刚ddl语句前面加上dbo".into(),
            allow_new_members: true,
            separate_sql_member: true,
            ..Default::default()
        };
        let plan = validate_and_normalize_revision_plan(parsed, &tasks, &req)
            .expect("pure SQL dbo fix should validate cleanly");
        assert!(!plan.cascading);
        assert!(plan.requires_sql);
        assert!(plan.new_members.is_empty());
        let selected_ids: Vec<&str> = plan
            .members
            .iter()
            .filter(|m| m.selected)
            .map(|m| m.task_id.as_str())
            .collect();
        assert_eq!(selected_ids, vec!["tsk-sql-n0"]);
    }

    #[test]
    fn validate_revision_plan_rejects_contradictory_requires_sql_and_empty_selection() {
        let tasks = sample_revision_tasks();
        let req = RevisionPlanRequest {
            instruction: "吧刚刚ddl语句前面加上dbo".into(),
            allow_new_members: true,
            separate_sql_member: true,
            ..Default::default()
        };

        // 1. Contradictory: requiresSql=true yet existing SQL member not selected -> must error (no silent fallback)
        let bad_sql_json = r#"{
            "cascading": true,
            "requiresSql": true,
            "summary": "改后端和前端",
            "members": [
                {"taskId": "tsk-sql-n0", "selected": false, "roleInChange": "unaffected", "waveOrder": 0, "instruction": "", "reason": ""},
                {"taskId": "tsk-be-87bb8", "selected": true, "roleInChange": "primary", "waveOrder": 1, "instruction": "改后端", "reason": ""}
            ],
            "newMembers": []
        }"#;
        let parsed_bad = parse_revision_plan_json(bad_sql_json).unwrap();
        let err = validate_and_normalize_revision_plan(parsed_bad, &tasks, &req).unwrap_err();
        assert!(err.contains("requiresSql=true"));
        assert!(err.contains("tsk-sql-n0"));

        // 2. Empty selection -> must error
        let empty_json = r#"{
            "cascading": false,
            "requiresSql": false,
            "summary": "无人修改",
            "members": [
                {"taskId": "tsk-sql-n0", "selected": false},
                {"taskId": "tsk-be-87bb8", "selected": false},
                {"taskId": "tsk-fe-6e3aa", "selected": false}
            ],
            "newMembers": []
        }"#;
        let parsed_empty = parse_revision_plan_json(empty_json).unwrap();
        assert!(validate_and_normalize_revision_plan(parsed_empty, &tasks, &req).is_err());

        // 3. Duplicate SQL in newMembers gets merged back into existing SQL member instead of duplicating
        let dup_sql_json = r#"{
            "cascading": false,
            "requiresSql": true,
            "summary": "补齐 dbo 前缀",
            "members": [
                {"taskId": "tsk-sql-n0", "selected": false},
                {"taskId": "tsk-be-87bb8", "selected": false},
                {"taskId": "tsk-fe-6e3aa", "selected": false}
            ],
            "newMembers": [
                {"projectName": "SQL增量脚本", "title": "补 dbo", "domain": "sql", "waveOrder": 1, "instruction": "给 DDL 加上 dbo. 架构前缀", "reason": "SQL 改表"}
            ]
        }"#;
        let parsed_dup = parse_revision_plan_json(dup_sql_json).unwrap();
        let merged = validate_and_normalize_revision_plan(parsed_dup, &tasks, &req).unwrap();
        assert!(merged.new_members.is_empty());
        let sql_m = merged
            .members
            .iter()
            .find(|m| m.task_id == "tsk-sql-n0")
            .unwrap();
        assert!(sql_m.selected);
        assert_eq!(sql_m.wave_order, 1);
        assert!(sql_m.instruction.contains("dbo."));
    }

    #[test]
    fn build_aux_chat_options_preserves_reasoning_headroom_and_omits_tool_choice_none() {
        let mut base = ChatOptions::default();
        base.max_tokens = Some(4096);
        let opts = build_aux_chat_options(&base, AUX_LLM_MIN_OUTPUT_TOKENS, ReasoningEffort::Low);
        assert_eq!(opts.max_tokens, Some(16_384));
        assert!(matches!(opts.tool_choice, ToolChoice::Auto));
        assert_eq!(opts.reasoning_effort, Some(ReasoningEffort::Low));

        base.max_tokens = Some(128_000);
        let capped = build_aux_chat_options(&base, AUX_LLM_MIN_OUTPUT_TOKENS, ReasoningEffort::Low);
        assert_eq!(capped.max_tokens, Some(32_768));
    }

    #[tokio::test]
    async fn stream_aux_completion_with_retry_recovers_from_resumable_midstream_eof() {
        use async_trait::async_trait;
        use futures::stream;
        use std::sync::atomic::{AtomicU32, Ordering};
        use zap_kernel::stream::ProviderError;
        use zap_kernel::tool::ToolDef;

        struct FlakyProvider {
            calls: AtomicU32,
        }

        #[async_trait]
        impl LlmProvider for FlakyProvider {
            fn model_name(&self) -> &str {
                "test-reasoning-model"
            }

            async fn chat_stream(
                &self,
                _messages: &[Message],
                _tools: &[ToolDef],
                _options: &ChatOptions,
            ) -> Result<futures::stream::BoxStream<'static, StreamEvent>, ProviderError>
            {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    Ok(Box::pin(stream::iter(vec![
                        StreamEvent::Reasoning("thinking deeply before json...".into()),
                        StreamEvent::Error(ProviderError {
                            retryable: false,
                            resumable: true,
                            message: "unexpected EOF during chunk size line".into(),
                            ..Default::default()
                        }),
                    ])))
                } else {
                    Ok(Box::pin(stream::iter(vec![
                        StreamEvent::TextDelta("{\"ok\":true}".into()),
                        StreamEvent::Done { truncated: false },
                    ])))
                }
            }
        }

        let flaky = Arc::new(FlakyProvider {
            calls: AtomicU32::new(0),
        });
        let provider: Arc<dyn LlmProvider> = flaky.clone();
        let res = stream_aux_completion_with_retry(
            &provider,
            &[Message::user("hi")],
            &ChatOptions::default(),
            10,
            2,
            "test_aux_retry",
        )
        .await
        .expect("should succeed on second attempt after resumable stream drop");
        assert_eq!(res, "{\"ok\":true}");
        assert_eq!(flaky.calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn normalize_new_run_analysis_checks_only_affected_projects_and_honors_lead_chosen_agents() {
        let agents = test_agents();
        let linked_projects = vec![
            TeamProjectPreset {
                id: "sel_1".into(),
                name: "JAVA".into(),
                domain: "backend".into(),
                working_dir: "D:/work/JAVA".into(),
                agent_id: "none".into(),
                avatar_id: String::new(),
                model: String::new(),
                notes: String::new(),
                sort_order: 0,
                updated_at: String::new(),
            },
            TeamProjectPreset {
                id: "sel_2".into(),
                name: "html".into(),
                domain: "frontend".into(),
                working_dir: "D:/work/html".into(),
                agent_id: "none".into(),
                avatar_id: String::new(),
                model: String::new(),
                notes: String::new(),
                sort_order: 1,
                updated_at: String::new(),
            },
            TeamProjectPreset {
                id: "sel_3".into(),
                name: "uniapp".into(),
                domain: "mobile".into(),
                working_dir: "D:/work/uniapp".into(),
                agent_id: "none".into(),
                avatar_id: String::new(),
                model: String::new(),
                notes: String::new(),
                sort_order: 2,
                updated_at: String::new(),
            },
        ];

        let raw = r####"{
            "title": "公告弹框新增倒计时",
            "requires_db": true,
            "execution_plan": "### 需求分析\n- JAVA: 需在 AnnouncementController 增加 endTime 字段\n- html: 弹框组件增加 5 秒倒计时关闭限制\n- uniapp: 本次仅改 PC 端，暂不涉及",
            "clarifications": [],
            "tasks": [
                {"key":"t1","project_id":"sel_1","domain":"backend","agent_id":"backend","selected":true,"reason":"需修改后端公告接口与过滤条件","title":"后端公告接口扩展","description":"新增维护结束时间字段"},
                {"key":"t2","project_id":"sel_2","domain":"frontend","agent_id":"frontend","selected":true,"reason":"PC 弹框需加 5 秒倒计时","title":"PC 公告弹框倒计时","description":"倒计时结束前禁止关闭"},
                {"key":"t3","project_id":"sel_3","domain":"mobile","agent_id":"xiaoli","selected":false,"reason":"本次仅改 PC 端，不涉及移动端","title":"移动端","description":""}
            ]
        }"####;
        let parsed = parse_json_from_text::<LlmPlanOutput>(raw).expect("valid plan json");
        let res = normalize_new_run_analysis(
            parsed,
            "公告弹框增加维护结束时间，PC端增加5秒倒计时",
            "pipeline",
            &linked_projects,
            &[],
            &agents,
            None,
        )
        .expect("normalize succeeds");

        assert!(res.requires_db);
        assert!(res.analysis.contains("AnnouncementController"));
        // Auto-prepends dedicated SQL agent when requires_db=true
        let sql_a = res
            .agents
            .iter()
            .find(|a| a.domain == "sql")
            .expect("auto sql agent");
        assert!(sql_a.selected);
        assert_eq!(sql_a.working_dir, "D:/work/JAVA");
        assert_eq!(sql_a.wave_order, 1);

        let be_a = res.agents.iter().find(|a| a.project_id == "sel_1").unwrap();
        assert!(be_a.selected);
        assert_eq!(be_a.agent_id, "backend");
        assert_eq!(be_a.agent_label, "⚙ 后端大白");

        let fe_a = res.agents.iter().find(|a| a.project_id == "sel_2").unwrap();
        assert!(fe_a.selected);
        assert_eq!(fe_a.agent_id, "frontend");

        let mob_a = res.agents.iter().find(|a| a.project_id == "sel_3").unwrap();
        assert!(!mob_a.selected);
        assert_eq!(mob_a.wave_order, 0);
        assert_eq!(mob_a.agent_id, "xiaoli");
    }

    #[tokio::test]
    async fn run_lead_readonly_inspection_turn_registers_readonly_context_and_cleans_up_session() {
        use std::sync::Mutex;

        struct SpyHost {
            observed_mode: Mutex<Option<TeamToolAccessMode>>,
            observed_guard: Mutex<String>,
            deleted_sessions: Mutex<Vec<String>>,
            reply: String,
        }

        #[async_trait::async_trait]
        impl TeamHost for SpyHost {
            async fn current_working_dir(&self) -> PathBuf {
                std::env::temp_dir()
            }
            fn list_projects(&self) -> Vec<HostProjectInfo> {
                Vec::new()
            }
            fn hash_path(&self, _path: &Path) -> String {
                "hash_spy".to_string()
            }
            fn list_models(&self) -> (String, Vec<HostModelInfo>) {
                ("gpt-5".to_string(), Vec::new())
            }
            async fn run_child_turn(
                &self,
                req: HostChildTurnRequest,
                _cancel: CancellationToken,
            ) -> Result<(String, Vec<String>), String> {
                let ctx = super::super::tools::get_team_session_ctx(&req.session_id);
                *self.observed_mode.lock().unwrap() = ctx.map(|c| c.access_mode);
                *self.observed_guard.lock().unwrap() = req.extra_system_append.unwrap_or_default();
                Ok((self.reply.clone(), Vec::new()))
            }
            async fn delete_session(
                &self,
                session_id: &str,
                _project_hash: Option<&str>,
            ) -> Result<bool, String> {
                self.deleted_sessions
                    .lock()
                    .unwrap()
                    .push(session_id.to_string());
                Ok(true)
            }
        }

        let tmp = std::env::temp_dir().join(format!(
            "zap_lead_ro_test_{}",
            uuid::Uuid::new_v4().simple()
        ));
        let _ = std::fs::create_dir_all(&tmp);
        let spy = Arc::new(SpyHost {
            observed_mode: Mutex::new(None),
            observed_guard: Mutex::new(String::new()),
            deleted_sessions: Mutex::new(Vec::new()),
            reply: r#"{"ok":true}"#.to_string(),
        });
        let host: Arc<dyn TeamHost> = spy.clone();
        let dirs = vec![(
            "demo-repo".to_string(),
            "backend".to_string(),
            path_to_clean_str(&tmp),
        )];
        let out = run_lead_readonly_inspection_turn(
            &host,
            "run_spy",
            "test",
            "gpt-5",
            "none",
            &dirs,
            &tmp,
            "analyze requirement",
            &[],
            Some(30),
            None,
            None,
        )
        .await
        .expect("readonly turn succeeds");

        assert_eq!(out, r#"{"ok":true}"#);
        assert_eq!(
            *spy.observed_mode.lock().unwrap(),
            Some(TeamToolAccessMode::LeadReadOnly)
        );
        assert!(spy.observed_guard.lock().unwrap().contains("demo-repo"));
        let deleted = spy.deleted_sessions.lock().unwrap().clone();
        assert_eq!(deleted.len(), 1);
        assert!(deleted[0].starts_with("team_lead_test_"));
        assert!(super::super::tools::get_team_session_ctx(&deleted[0]).is_none());

        // When retain_unowned_session=true, successful turn retains the session and returns its id
        let (out2, kept_sid) = run_lead_readonly_inspection_turn_with_retention(
            &host,
            "",
            "plan",
            "gpt-5",
            "none",
            &dirs,
            &tmp,
            "analyze requirement",
            &[],
            Some(30),
            None,
            None,
            true,
        )
        .await
        .expect("retained readonly turn succeeds");
        assert_eq!(out2, r#"{"ok":true}"#);
        assert!(kept_sid.starts_with("team_lead_plan_"));
        assert_eq!(
            spy.deleted_sessions.lock().unwrap().len(),
            1,
            "retained lead session must not be deleted on success"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn lead_readonly_mode_excludes_team_ask_peer_and_caps_rounds() {
        let sid = format!("team_lead_caps_{}", uuid::Uuid::new_v4().simple());
        register_team_session_ctx(
            &sid,
            ActiveTeamSessionCtx {
                run_id: "r_cap".to_string(),
                task_id: String::new(),
                domain: "general".to_string(),
                actor_label: "主控需求分析".to_string(),
                provider_name: "gpt-5".to_string(),
                access_mode: TeamToolAccessMode::LeadReadOnly,
            },
        );
        let cfg = zap_config::Config::default();
        let mut rt = zap_coding::CodingRuntimeConfig::from_config(
            &cfg,
            Path::new("."),
            None,
            None,
            false,
            false,
        );
        super::super::tools::apply_session_team_tools(&mut rt, Some(&sid));
        unregister_team_session_ctx(&sid);

        assert_eq!(rt.turn_max_rounds, 12);
        let allow = rt.tool_allowlist.expect("lead allowlist");
        assert!(allow.iter().any(|t| t == "code_explore"));
        assert!(allow.iter().any(|t| t == "grep"));
        assert!(allow.iter().any(|t| t == "read"));
        assert!(!allow.iter().any(|t| t == "team_ask_peer"));
        assert!(!rt.extra_tools.iter().any(|t| t.name() == "team_ask_peer"));
    }

    #[test]
    fn normalize_new_run_analysis_preserves_explicit_general_doc_assembly_depends_on_and_wave_order(
    ) {
        let linked_projects = vec![
            TeamProjectPreset {
                id: "sel_1".into(),
                name: ".venv".into(),
                domain: "backend".into(),
                working_dir: "D:/.venv/.venv".into(),
                agent_id: "arch".into(),
                avatar_id: String::new(),
                model: String::new(),
                notes: String::new(),
                sort_order: 0,
                updated_at: String::new(),
            },
            TeamProjectPreset {
                id: "sel_2".into(),
                name: "tsm-server".into(),
                domain: "backend".into(),
                working_dir: "D:/MZ/tsm-server".into(),
                agent_id: "be".into(),
                avatar_id: String::new(),
                model: String::new(),
                notes: String::new(),
                sort_order: 1,
                updated_at: String::new(),
            },
            TeamProjectPreset {
                id: "sel_3".into(),
                name: "tsm-ui".into(),
                domain: "frontend".into(),
                working_dir: "D:/MZ/tsm-ui".into(),
                agent_id: "fe".into(),
                avatar_id: String::new(),
                model: String::new(),
                notes: String::new(),
                sort_order: 2,
                updated_at: String::new(),
            },
            TeamProjectPreset {
                id: "sel_4".into(),
                name: "tsm-mobile".into(),
                domain: "mobile".into(),
                working_dir: "D:/MZ/tsm-mobile".into(),
                agent_id: "fe".into(),
                avatar_id: String::new(),
                model: String::new(),
                notes: String::new(),
                sort_order: 3,
                updated_at: String::new(),
            },
            TeamProjectPreset {
                id: "sel_5".into(),
                name: "GMZ".into(),
                domain: "frontend".into(),
                working_dir: "D:/GMZ".into(),
                agent_id: "fe".into(),
                avatar_id: String::new(),
                model: String::new(),
                notes: String::new(),
                sort_order: 4,
                updated_at: String::new(),
            },
        ];

        let raw = r####"{
            "title": "27项民宗核心功能详细设计与表结构文档",
            "requires_db": false,
            "execution_plan": "Wave 1 并行五仓逆向核查；Wave 2 全局架构师文档总装。",
            "clarifications": [],
            "tasks": [
                {"key":"t1","project_id":"sel_2","domain":"backend","selected":true,"title":"梳理 tsm-server","depends_on":[]},
                {"key":"t2","project_id":"sel_1","domain":"backend","selected":true,"title":"梳理 .venv","depends_on":[]},
                {"key":"t3","project_id":"sel_3","domain":"frontend","selected":true,"title":"梳理 tsm-ui","depends_on":[]},
                {"key":"t4","project_id":"sel_4","domain":"mobile","selected":true,"title":"梳理 tsm-mobile","depends_on":[]},
                {"key":"t5","project_id":"sel_5","domain":"frontend","selected":true,"title":"梳理 GMZ","depends_on":[]},
                {"key":"t6","project_id":"","domain":"general","selected":true,"title":"总装 27 项功能详细设计文档","depends_on":["t1","t2","t3","t4","t5"]},
                {"key":"t7","project_id":"","domain":"sql","selected":false,"title":"可选 SQL","depends_on":[]},
                {"key":"t8","project_id":"","domain":"qa","selected":false,"title":"不涉及 QA","depends_on":["t6"]}
            ]
        }"####;
        let parsed = parse_json_from_text::<LlmPlanOutput>(raw).expect("valid plan json");
        let res = normalize_new_run_analysis(
            parsed,
            "为 27 项功能编写详细设计文档与表设计",
            "pipeline",
            &linked_projects,
            &[],
            &[],
            None,
        )
        .expect("normalize succeeds");

        assert!(!res.requires_db);
        // 5 个源码仓独立并行，全部位于第 1 批且无前置依赖
        for pid in ["sel_1", "sel_2", "sel_3", "sel_4", "sel_5"] {
            let a = res.agents.iter().find(|x| x.project_id == pid).unwrap();
            assert!(a.selected);
            assert_eq!(a.wave_order, 1, "source repo {pid} should be wave 1");
            assert!(
                a.depends_on.is_empty(),
                "source repo {pid} should have no deps"
            );
        }
        // 总装 general 显式依赖全部 5 个源码仓，必须落入第 2 批
        let gen_a = res
            .agents
            .iter()
            .find(|x| x.domain == "general")
            .expect("doc assembly agent");
        assert!(gen_a.selected);
        assert_eq!(gen_a.wave_order, 2);
        assert_eq!(gen_a.depends_on.len(), 5);
        for pid in ["sel_1", "sel_2", "sel_3", "sel_4", "sel_5"] {
            let up_key = &res.agents.iter().find(|x| x.project_id == pid).unwrap().key;
            assert!(
                gen_a.depends_on.contains(up_key),
                "doc assembly should depend on {up_key} ({pid})"
            );
        }
    }

    #[test]
    fn materialize_planned_tasks_preserves_general_depends_on_and_assigns_wave_2() {
        struct DummyHost;
        #[async_trait::async_trait]
        impl TeamHost for DummyHost {
            async fn current_working_dir(&self) -> PathBuf {
                PathBuf::from(".")
            }
            fn list_projects(&self) -> Vec<crate::host::HostProjectInfo> {
                Vec::new()
            }
            fn hash_path(&self, _path: &Path) -> String {
                "h1".to_string()
            }
            fn list_models(&self) -> (String, Vec<crate::host::HostModelInfo>) {
                ("m1".to_string(), Vec::new())
            }
            async fn run_child_turn(
                &self,
                _req: HostChildTurnRequest,
                _cancel: CancellationToken,
            ) -> Result<(String, Vec<String>), String> {
                Ok((String::new(), Vec::new()))
            }
        }

        let raw_tasks = vec![
            LlmPlannedTask {
                key: "t1".into(),
                project_id: String::new(),
                domain: "backend".into(),
                agent_id: String::new(),
                selected: true,
                reason: String::new(),
                title: "后端逆向核查".into(),
                description: "核查后端".into(),
                acceptance_criteria: String::new(),
                depends_on: vec![],
            },
            LlmPlannedTask {
                key: "t2".into(),
                project_id: String::new(),
                domain: "frontend".into(),
                agent_id: String::new(),
                selected: true,
                reason: String::new(),
                title: "前端逆向核查".into(),
                description: "核查前端".into(),
                acceptance_criteria: String::new(),
                depends_on: vec![],
            },
            LlmPlannedTask {
                key: "t3".into(),
                project_id: String::new(),
                domain: "general".into(),
                agent_id: String::new(),
                selected: true,
                reason: String::new(),
                title: "总装设计文档".into(),
                description: "汇总前后端契约并生成文档".into(),
                acceptance_criteria: String::new(),
                depends_on: vec!["t1".into(), "t2".into()],
            },
        ];

        let tasks = materialize_planned_tasks(
            &DummyHost,
            "run-test",
            "编写设计文档",
            "pipeline",
            "m1",
            Path::new("."),
            raw_tasks,
            &[],
            &[],
            &[],
            &[],
            None,
        );
        assert_eq!(tasks.len(), 3);
        let be = tasks.iter().find(|t| t.domain == "backend").unwrap();
        let fe = tasks.iter().find(|t| t.domain == "frontend").unwrap();
        let gen = tasks.iter().find(|t| t.domain == "general").unwrap();
        assert_eq!(be.wave, 1);
        assert_eq!(fe.wave, 1);
        assert_eq!(gen.wave, 2);
        assert!(gen.depends_on.contains(&be.id));
        assert!(gen.depends_on.contains(&fe.id));

        // 同时验证 create_run_from_analyzed_plan 建单路径：
        // (1) 携带显式 depends_on 时精确建边；(2) 无 depends_on 但 wave_order=2（无 SQL 成员）时自动依赖第 1 批成员
        let checked_legacy_wave = vec![
            NewRunAnalyzedAgent {
                key: "a1".into(),
                selected: true,
                project_id: "p1".into(),
                project_name: "tsm-server".into(),
                domain: "backend".into(),
                working_dir: "D:/MZ/tsm-server".into(),
                wave_order: 1,
                depends_on: vec![],
                title: "梳理后端".into(),
                ..Default::default()
            },
            NewRunAnalyzedAgent {
                key: "a2".into(),
                selected: true,
                project_id: "p2".into(),
                project_name: "tsm-ui".into(),
                domain: "frontend".into(),
                working_dir: "D:/MZ/tsm-ui".into(),
                wave_order: 1,
                depends_on: vec![],
                title: "梳理前端".into(),
                ..Default::default()
            },
            NewRunAnalyzedAgent {
                key: "a3".into(),
                selected: true,
                project_id: String::new(),
                project_name: "通用项目".into(),
                domain: "general".into(),
                working_dir: "D:/MZ/tsm-server".into(),
                wave_order: 2,
                depends_on: vec![],
                title: "总装文档".into(),
                ..Default::default()
            },
        ];
        let built_legacy = build_tasks_from_analyzed_agents(
            &DummyHost,
            "run-legacy-wave",
            "编写设计文档",
            "pipeline",
            "m1",
            checked_legacy_wave,
            &HashMap::new(),
            &[],
            "2026-12-03 10:00:00",
        );
        let b_be = built_legacy.iter().find(|t| t.domain == "backend").unwrap();
        let b_fe = built_legacy
            .iter()
            .find(|t| t.domain == "frontend")
            .unwrap();
        let b_gen = built_legacy.iter().find(|t| t.domain == "general").unwrap();
        assert_eq!(b_be.wave, 1);
        assert_eq!(b_fe.wave, 1);
        assert_eq!(b_gen.wave, 2);
        assert!(b_gen.depends_on.contains(&b_be.id));
        assert!(b_gen.depends_on.contains(&b_fe.id));
    }
}
