//! Zap 扩展模块薄适配层：将独立 crate `zap-neural-memory` 与 `zap-agent-teams`
//! 接入 `zap-daemon` 主生命周期，避免主干代码与扩展实现发生耦合冲突。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::{
    http::StatusCode,
    response::{IntoResponse, Json},
};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use zap_agent_teams::{
    HostChildTurnEvent, HostChildTurnObserver, HostChildTurnRequest, HostModelInfo,
    HostProjectInfo, TeamHost,
};
use zap_coding::CodingRuntimeConfig;
use zap_kernel::message::Message;
use zap_neural_memory::NeuralMemoryBinding;
use zap_telemetry::{CurrentContext, SessionMode};

use crate::{AppState, ChatAdmissionMode, ChatEvent, ChatRequest};

struct DaemonTeamHost(AppState);

impl DaemonTeamHost {
    async fn run_child_turn_inner(
        &self,
        req: HostChildTurnRequest,
        cancel: CancellationToken,
        observer: Option<HostChildTurnObserver>,
    ) -> Result<(String, Vec<String>), String> {
        let req_images: Vec<crate::ImageInput> = req
            .images
            .iter()
            .map(|(media_type, data)| crate::ImageInput {
                media_type: media_type.clone(),
                data: data.clone(),
            })
            .collect();

        let mut admitted_opt = None;
        for attempt_idx in 0..4 {
            if cancel.is_cancelled() {
                return Err("已取消或暂停".to_string());
            }
            let chat_req = ChatRequest {
                message: req.message.clone(),
                working_dir: Some(req.working_dir.clone()),
                provider: req.provider.clone(),
                session_id: Some(req.session_id.clone()),
                request_id: Some(format!(
                    "req_team_{}_{}",
                    req.session_id,
                    uuid::Uuid::new_v4().simple()
                )),
                images: req_images.clone(),
                approval_mode: Some(crate::approval_mode::ApprovalMode::Auto),
                extra_system_append: req.extra_system_append.clone(),
                session_title: req.session_title.clone(),
                is_scheduled: false,
                is_team: true,
            };
            match crate::admit_chat_turn(&self.0, chat_req, ChatAdmissionMode::RejectIfBusy, None)
                .await
            {
                Ok(admitted) => {
                    admitted_opt = Some(admitted);
                    break;
                }
                Err(crate::ActiveChatAdmissionError::SessionBusy) if attempt_idx < 3 => {
                    // 若上一回合正处于 Done/Stopped 后的 runtime 关闭收尾期，精准等待 complete() 释放；
                    // 若确实有原生会话正在活跃运行，仅短宽限期后给出明确提示而不强抢原对话。
                    let released = self
                        .0
                        .active_chats
                        .wait_for_session_release(
                            &req.session_id,
                            Duration::from_secs(25),
                            Duration::from_secs(3),
                            &cancel,
                        )
                        .await;
                    if cancel.is_cancelled() {
                        return Err("已取消或暂停".to_string());
                    }
                    if !released {
                        return Err(format!(
                            "子智能体原生会话 `{}` 当前仍在运行中（可能在原生会话窗口生成回复或上一轮尚未完全退出），请等待输出完成或先停止后再继续",
                            req.session_id
                        ));
                    }
                }
                Err(crate::ActiveChatAdmissionError::SessionBusy) => {
                    return Err(format!(
                        "子智能体原生会话 `{}` 持续占用中，请确认原生会话已停止后再重试",
                        req.session_id
                    ));
                }
                Err(e) => {
                    return Err(format!("无法启动子智能体会话 `{}`: {e:?}", req.session_id));
                }
            }
        }
        let admitted = admitted_opt
            .ok_or_else(|| format!("无法启动子智能体会话 `{}`: 会话持续占用中", req.session_id))?;

        let crate::AdmittedChatTurn {
            request: admitted_req,
            operation_id,
            cancellation: cancel_token,
            mut rx,
            fan_tx,
            terminal_sent,
            ..
        } = admitted;

        struct ChildTurnCleanupGuard {
            active: bool,
            active_chats: crate::ActiveChatRegistry,
            operation_id: String,
            inner_cancel: CancellationToken,
            cancel_watch: tokio::task::AbortHandle,
        }

        impl ChildTurnCleanupGuard {
            fn disarm(&mut self) {
                self.active = false;
                self.cancel_watch.abort();
            }
        }

        impl Drop for ChildTurnCleanupGuard {
            fn drop(&mut self) {
                self.cancel_watch.abort();
                if self.active {
                    self.inner_cancel.cancel();
                    let chats = self.active_chats.clone();
                    let op_id = self.operation_id.clone();
                    if let Ok(rt) = tokio::runtime::Handle::try_current() {
                        rt.spawn(async move {
                            chats.stop_operation(&op_id).await;
                        });
                    }
                }
            }
        }

        let cancel_watch = {
            let ext_cancel = cancel.clone();
            let inner_cancel = cancel_token.clone();
            let stop_chats = self.0.active_chats.clone();
            let stop_op = operation_id.clone();
            tokio::spawn(async move {
                ext_cancel.cancelled().await;
                stop_chats.stop_operation(&stop_op).await;
                inner_cancel.cancel();
            })
        };
        let mut cleanup_guard = ChildTurnCleanupGuard {
            active: true,
            active_chats: self.0.active_chats.clone(),
            operation_id: operation_id.clone(),
            inner_cancel: cancel_token.clone(),
            cancel_watch: cancel_watch.abort_handle(),
        };

        let cleanup_chats = self.0.active_chats.clone();
        let cleanup_op = operation_id.clone();
        let mcp_pool = self.0.mcp_pool.clone();
        let telemetry = self.0.telemetry.clone();
        let pending_permissions = self.0.pending_permissions.clone();
        let pending_user_inputs = self.0.pending_user_inputs.clone();
        let op_for_proc = operation_id.clone();
        let cancel_for_proc = cancel_token.clone();
        let active_chats_for_proc = self.0.active_chats.clone();

        let ctx = CurrentContext {
            mode: Some(SessionMode::Channel),
            session_id: None,
            ..CurrentContext::current()
        };

        let (proc_err_tx, mut proc_err_rx) = tokio::sync::oneshot::channel::<String>();

        let proc_task = tokio::spawn(async move {
            let res = CurrentContext::scope(ctx, || async move {
                crate::process_chat_request(
                    admitted_req,
                    fan_tx,
                    cancel_for_proc,
                    op_for_proc,
                    active_chats_for_proc,
                    mcp_pool,
                    telemetry,
                    pending_permissions,
                    pending_user_inputs,
                    false,
                    false,
                    terminal_sent,
                    true,
                    Some(crate::approval_mode::ApprovalMode::Auto),
                )
                .await
            })
            .await;
            if let Err(e) = res {
                tracing::warn!("[zap-agent-teams] child session turn error: {e}");
                let _ = proc_err_tx.send(e.to_string());
            }
            cleanup_chats.complete(&cleanup_op).await;
        });

        let mut collected_text = String::new();
        let mut touched_files = Vec::new();
        let mut turn_err: Option<String> = None;
        let mut was_cancelled = false;

        while let Some(evt) = rx.recv().await {
            match evt {
                ChatEvent::RuntimeInfo { provider, model } => {
                    if let Some(obs) = observer.as_ref() {
                        obs(HostChildTurnEvent::RuntimeInfo { provider, model });
                    }
                }
                ChatEvent::ReasoningDelta { content, .. } => {
                    if let Some(obs) = observer.as_ref() {
                        obs(HostChildTurnEvent::ReasoningDelta(content));
                    }
                }
                ChatEvent::TextDelta { content, .. } => {
                    if let Some(obs) = observer.as_ref() {
                        obs(HostChildTurnEvent::TextDelta(content.clone()));
                    }
                    collected_text.push_str(&content);
                }
                ChatEvent::ToolCallStarted {
                    id,
                    name,
                    arguments,
                    ..
                } => {
                    if let Some(obs) = observer.as_ref() {
                        obs(HostChildTurnEvent::ToolStarted {
                            id: id.clone(),
                            name: name.clone(),
                            arguments: arguments.clone(),
                        });
                    }
                    if matches!(name.as_str(), "edit" | "write") {
                        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&arguments) {
                            if let Some(p) = val.get("path").and_then(|v| v.as_str()) {
                                let clean = p.trim().replace('\\', "/");
                                if !clean.is_empty() && !touched_files.contains(&clean) {
                                    touched_files.push(clean);
                                }
                            }
                        }
                    }
                }
                ChatEvent::ToolFinished { id, success } => {
                    if let Some(obs) = observer.as_ref() {
                        obs(HostChildTurnEvent::ToolFinished { id, success });
                    }
                }
                ChatEvent::ToolCallResult {
                    id,
                    name,
                    output,
                    success,
                    duration_ms,
                } => {
                    if let Some(obs) = observer.as_ref() {
                        obs(HostChildTurnEvent::ToolResult {
                            id,
                            name,
                            output,
                            success,
                            duration_ms,
                        });
                    }
                }
                ChatEvent::Done { message, .. } => {
                    if collected_text.trim().is_empty() {
                        if let Some(m) = message {
                            collected_text = m;
                        }
                    }
                    break;
                }
                ChatEvent::Error { message, .. } => {
                    turn_err = Some(message);
                    break;
                }
                ChatEvent::Stopped => {
                    if cancel.is_cancelled() {
                        was_cancelled = true;
                    }
                    break;
                }
                _ => {}
            }
        }

        drop(rx);
        if was_cancelled || cancel.is_cancelled() {
            self.0.active_chats.stop_operation(&operation_id).await;
        }
        // 必须等待后台 process_chat_request 执行完 runtime 关闭与 active_chats.complete()，
        // 彻底杜绝下一轮返工/续跑立即复用同一 session_id 时撞上 SessionBusy。
        let wait_limit = if was_cancelled || cancel.is_cancelled() {
            Duration::from_secs(10)
        } else {
            Duration::from_secs(20)
        };
        if tokio::time::timeout(wait_limit, proc_task).await.is_ok() {
            cleanup_guard.disarm();
        } else {
            tracing::warn!(
                session_id = %req.session_id,
                operation_id = %operation_id,
                "[zap-agent-teams] child session post-turn cleanup timed out; forcing stop_operation"
            );
            self.0.active_chats.stop_operation(&operation_id).await;
        }

        if was_cancelled || cancel.is_cancelled() {
            return Err("已取消或暂停".to_string());
        }

        if turn_err.is_none() {
            if let Ok(err) = proc_err_rx.try_recv() {
                turn_err = Some(err);
            }
        }

        if let Some(err) = turn_err {
            if collected_text.trim().is_empty() {
                return Err(err);
            }
        }
        Ok((collected_text, touched_files))
    }
}

#[async_trait::async_trait]
impl TeamHost for DaemonTeamHost {
    async fn current_working_dir(&self) -> PathBuf {
        self.0.project.read().await.working_dir.clone()
    }

    fn list_projects(&self) -> Vec<HostProjectInfo> {
        crate::list_projects()
            .unwrap_or_default()
            .into_iter()
            .map(|p| HostProjectInfo {
                hash: p.hash,
                name: p.name,
                working_dir: p.working_dir,
                session_count: p.session_count,
            })
            .collect()
    }

    fn hash_path(&self, path: &Path) -> String {
        crate::hash_path(path)
    }

    fn list_models(&self) -> (String, Vec<HostModelInfo>) {
        match crate::api_config::load_config() {
            Ok(c) => {
                let resp = crate::api_config::config_response(&c);
                let list = resp
                    .providers
                    .into_iter()
                    .map(|p| HostModelInfo {
                        name: p.name,
                        model: p.model,
                        is_default: p.is_default,
                    })
                    .collect();
                (resp.default_provider, list)
            }
            Err(_) => (String::new(), Vec::new()),
        }
    }

    async fn run_child_turn(
        &self,
        req: HostChildTurnRequest,
        cancel: CancellationToken,
    ) -> Result<(String, Vec<String>), String> {
        self.run_child_turn_inner(req, cancel, None).await
    }

    async fn run_child_turn_observed(
        &self,
        req: HostChildTurnRequest,
        cancel: CancellationToken,
        observer: Option<HostChildTurnObserver>,
    ) -> Result<(String, Vec<String>), String> {
        self.run_child_turn_inner(req, cancel, observer).await
    }

    async fn stop_session(&self, session_id: &str, timeout: Duration) -> bool {
        let sid = session_id.trim();
        if sid.is_empty() {
            return true;
        }
        self.0
            .active_chats
            .stop_and_wait(sid.to_string(), Some(timeout))
            .await
    }

    async fn is_session_busy(&self, session_id: &str) -> bool {
        let sid = session_id.trim();
        if sid.is_empty() {
            return false;
        }
        let active_ids = self.0.active_chats.active_session_ids().await;
        if active_ids.iter().any(|id| id == sid) {
            return true;
        }
        if crate::native_live::live_running_session_id().as_deref() == Some(sid) {
            return true;
        }
        zap_coding::session_runtime_registry::SessionRuntimeRegistry::global()
            .live_turn_session_ids()
            .iter()
            .any(|id| id == sid)
    }

    fn load_session_messages(
        &self,
        session_id: &str,
        working_dir: &Path,
    ) -> Result<Vec<Message>, String> {
        let sid = session_id.trim();
        if sid.is_empty() {
            return Err("session_id 为空".to_string());
        }
        // 1. 优先读取内存注册表中的实时会话快照
        let reg = zap_coding::session_runtime_registry::SessionRuntimeRegistry::global();
        if let Some(snap) = reg.snapshot(&sid.to_string()) {
            if !snap.messages.is_empty() {
                return Ok(snap.messages);
            }
        }
        // 2. 按工作目录对应的 project bucket 读取磁盘权威快照
        let sessions_root = zap_capabilities::session::SessionManager::sessions_root();
        if !working_dir.as_os_str().is_empty() {
            let hash = crate::hash_path(working_dir);
            let mgr =
                zap_capabilities::session::SessionManager::with_root(sessions_root.join(&hash));
            if let Ok(snap) = mgr.load_snapshot(sid) {
                return Ok(snap.messages);
            }
        }
        // 3. 兜底扫描各 project bucket（兼容工作目录大小写/路径规范化差异）
        if let Ok(entries) = std::fs::read_dir(&sessions_root) {
            for entry in entries.flatten() {
                if !entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false) {
                    continue;
                }
                let mgr = zap_capabilities::session::SessionManager::with_root(entry.path());
                if let Ok(snap) = mgr.load_snapshot(sid) {
                    return Ok(snap.messages);
                }
            }
        }
        Err(format!("未找到原生会话 `{sid}` 的历史快照"))
    }

    async fn delete_session(
        &self,
        session_id: &str,
        project_hash: Option<&str>,
    ) -> Result<bool, String> {
        let sid = session_id.trim().to_string();
        if sid.is_empty() || !zap_capabilities::session::is_team_session_id(&sid) {
            return Ok(false);
        }

        // 先尝试按调用方传入的 project_hash 定位；无效或缺失时跨桶精确反查
        let mut candidate_hash = project_hash
            .map(str::trim)
            .filter(|h| crate::valid_project_bucket(h))
            .map(str::to_string);

        let resolve_exact_hash = |id: String| async move {
            tokio::task::spawn_blocking(move || {
                crate::resolve_session_by_id(&id)
                    .ok()
                    .flatten()
                    .filter(|meta| {
                        meta.meta.id == id && crate::valid_project_bucket(&meta.project_hash)
                    })
                    .map(|meta| meta.project_hash)
            })
            .await
            .ok()
            .flatten()
        };

        if candidate_hash.is_none() {
            candidate_hash = resolve_exact_hash(sid.clone()).await;
        }
        let Some(mut hash) = candidate_hash else {
            return Ok(false);
        };

        match crate::native_live::release_idle_session_for_delete(&sid).await {
            Ok(()) => {}
            Err(crate::live_hub::HubError::ActiveTurn) => {
                return Err(format!("会话 `{sid}` 仍在执行中，暂跳过删除"));
            }
            Err(crate::live_hub::HubError::StaleBinding)
            | Err(crate::live_hub::HubError::RuntimeGenerationChanged { .. })
            | Err(crate::live_hub::HubError::Unbound) => {}
            Err(error) => {
                return Err(format!("释放旧会话 `{sid}` 租约失败: {error:?}"));
            }
        }

        let try_delete = |bucket: String, id: String| async move {
            tokio::task::spawn_blocking(move || crate::delete_session_file(&bucket, &id))
                .await
                .map_err(|e| anyhow::anyhow!(e.to_string()))?
        };

        match try_delete(hash.clone(), sid.clone()).await {
            Ok(()) => {
                crate::cleanup_deleted_session_resources(&self.0, &sid).await;
                Ok(true)
            }
            Err(err)
                if matches!(
                    err.downcast_ref::<zap_capabilities::session::SessionStoreError>(),
                    Some(zap_capabilities::session::SessionStoreError::NotFound { .. })
                ) =>
            {
                // 如果传入的 project_hash 已过时（例如工作目录变动），再按 session_id 精确反查一次
                if let Some(resolved_hash) = resolve_exact_hash(sid.clone()).await {
                    if resolved_hash != hash {
                        hash = resolved_hash;
                        match try_delete(hash, sid.clone()).await {
                            Ok(()) => {
                                crate::cleanup_deleted_session_resources(&self.0, &sid).await;
                                return Ok(true);
                            }
                            Err(retry_err)
                                if matches!(
                                    retry_err.downcast_ref::<zap_capabilities::session::SessionStoreError>(),
                                    Some(zap_capabilities::session::SessionStoreError::NotFound { .. })
                                ) =>
                            {
                                return Ok(false);
                            }
                            Err(retry_err) => {
                                return Err(format!("删除旧会话 `{sid}` 失败: {retry_err}"));
                            }
                        }
                    }
                }
                Ok(false)
            }
            Err(err) => Err(format!("删除旧会话 `{sid}` 失败: {err}")),
        }
    }
}

pub(crate) async fn apply_chat_extensions(
    runtime_cfg: &mut CodingRuntimeConfig,
    session_id: Option<&str>,
) {
    let _ = zap_neural_memory::apply_session_static_system_append(runtime_cfg, session_id).await;
    zap_agent_teams::apply_session_team_tools(runtime_cfg, session_id);
}

pub(crate) async fn apply_live_extensions(
    runtime_cfg: &mut CodingRuntimeConfig,
    session_id: Option<&str>,
) -> NeuralMemoryBinding {
    zap_neural_memory::apply_session_static_system_append(runtime_cfg, session_id).await
}

pub(crate) async fn note_fresh_session(session_id: &str, working_dir: &Path) {
    zap_neural_memory::note_fresh_session_static_agent(session_id, working_dir).await;
}

pub(crate) fn on_turn_snapshot(
    session_id: &str,
    working_dir: &Path,
    messages: &[Message],
    provider_name: &str,
) {
    zap_neural_memory::maybe_capture_turn_from_snapshot(
        session_id,
        working_dir,
        messages,
        provider_name,
    );
}

pub(crate) fn on_pre_compact_flush(session_id: &str) {
    zap_neural_memory::flush_session_drafts_async(session_id, None);
}

pub(crate) async fn handle_teams_rpc(
    state: AppState,
    action: String,
    payload: Value,
) -> axum::response::Response {
    let host: Arc<dyn TeamHost> = Arc::new(DaemonTeamHost(state));
    match zap_agent_teams::handle_rpc(host, action.as_str(), payload).await {
        Ok(val) => Json(val).into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "success": false, "error": err })),
        )
            .into_response(),
    }
}

pub(crate) fn handle_neural_rpc(action: &str, payload: &Value) -> axum::response::Response {
    match zap_neural_memory::handle_rpc(action, payload) {
        Ok(val) => Json(val).into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "success": false, "error": err })),
        )
            .into_response(),
    }
}
