//! 主控异步需求分析与返工评估作业管理器：
//! - 将 `new_run` / `revision` / `incremental` 三类主控只读源码勘察全面异步化，HTTP RPC 毫秒级返回 `jobId`，彻底消除 300s 阻塞超时；
//! - 实时记录阶段流转、只读工具调用轨迹（`code_explore`/`grep`/`glob`/`read`/`memory_recall`）、思考预览与文本输出预览，支持工作台实时展示与随时中止。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::host::{HostChildTurnEvent, HostChildTurnObserver, TeamHost};
use crate::types::{new_team_id, truncate_chars_safe};

const MAX_RETAINED_FINISHED_JOBS: usize = 24;
const MAX_TOOL_TRACES_PER_JOB: usize = 60;
const MAX_LOG_ENTRIES_PER_JOB: usize = 80;
const MAX_PREVIEW_CHARS: usize = 4000;

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn append_tail_bounded(buf: &mut String, delta: &str, max_chars: usize) {
    if delta.is_empty() {
        return;
    }
    buf.push_str(delta);
    let total_chars = buf.chars().count();
    if total_chars > max_chars {
        let drop_n = total_chars - max_chars;
        if let Some((byte_idx, _)) = buf.char_indices().nth(drop_n) {
            buf.drain(..byte_idx);
        }
    }
}

fn extract_tool_target_hint(name: &str, arguments: &str) -> String {
    let trimmed = arguments.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
        return truncate_chars_safe(trimmed, 120);
    };
    let get_s = |k: &str| {
        val.get(k)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    match name {
        "code_explore" => {
            let p = get_s("path").unwrap_or_default();
            let q = get_s("query").unwrap_or_default();
            match (p.is_empty(), q.is_empty()) {
                (false, false) => truncate_chars_safe(&format!("{p} · {q}"), 140),
                (false, true) => truncate_chars_safe(&p, 140),
                (true, false) => truncate_chars_safe(&q, 140),
                (true, true) => String::new(),
            }
        }
        "grep" => {
            let pat = get_s("pattern").unwrap_or_default();
            let p = get_s("path").unwrap_or_default();
            match (pat.is_empty(), p.is_empty()) {
                (false, false) => truncate_chars_safe(&format!("`{pat}` @ {p}"), 140),
                (false, true) => truncate_chars_safe(&format!("`{pat}`"), 140),
                (true, false) => truncate_chars_safe(&p, 140),
                (true, true) => String::new(),
            }
        }
        "glob" => {
            let pat = get_s("pattern").unwrap_or_default();
            let p = get_s("path").unwrap_or_default();
            match (pat.is_empty(), p.is_empty()) {
                (false, false) => truncate_chars_safe(&format!("{pat} @ {p}"), 140),
                (false, true) => truncate_chars_safe(&pat, 140),
                (true, false) => truncate_chars_safe(&p, 140),
                (true, true) => String::new(),
            }
        }
        "read" => {
            let p = get_s("path").unwrap_or_default();
            let kw = get_s("keyword").unwrap_or_default();
            if !p.is_empty() && !kw.is_empty() {
                truncate_chars_safe(&format!("{p} (keyword: {kw})"), 140)
            } else if !p.is_empty() {
                truncate_chars_safe(&p, 140)
            } else {
                truncate_chars_safe(trimmed, 120)
            }
        }
        "memory_recall" => get_s("query")
            .map(|q| truncate_chars_safe(&q, 120))
            .unwrap_or_default(),
        _ => get_s("path")
            .or_else(|| get_s("query"))
            .or_else(|| get_s("pattern"))
            .map(|s| truncate_chars_safe(&s, 120))
            .unwrap_or_else(|| truncate_chars_safe(trimmed, 100)),
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LeadAnalysisToolTrace {
    pub id: String,
    pub name: String,
    pub target: String,
    pub status: String,
    pub started_at_ms: u64,
    pub finished_at_ms: Option<u64>,
    pub duration_ms: Option<u64>,
    pub summary: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LeadAnalysisLogEntry {
    pub ts_ms: u64,
    pub phase: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LeadAnalysisJobSnapshot {
    pub job_id: String,
    pub kind: String,
    pub scope_key: String,
    pub run_id: String,
    pub title: String,
    pub status: String,
    pub phase: String,
    pub phase_label: String,
    pub model: String,
    pub session_id: String,
    pub started_at_ms: u64,
    pub updated_at_ms: u64,
    pub finished_at_ms: Option<u64>,
    pub elapsed_ms: u64,
    pub reasoning_preview: String,
    pub output_preview: String,
    pub tool_calls: Vec<LeadAnalysisToolTrace>,
    pub logs: Vec<LeadAnalysisLogEntry>,
    pub result: Option<Value>,
    pub error: String,
}

struct LeadJobEntry {
    state: Mutex<LeadAnalysisJobSnapshot>,
    cancel: CancellationToken,
    host: Arc<dyn TeamHost>,
}

fn job_registry() -> &'static Mutex<HashMap<String, Arc<LeadJobEntry>>> {
    static MAP: OnceLock<Mutex<HashMap<String, Arc<LeadJobEntry>>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn snapshot_with_elapsed(entry: &LeadJobEntry) -> LeadAnalysisJobSnapshot {
    let mut snap = entry
        .state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let end_ms = snap.finished_at_ms.unwrap_or_else(now_epoch_ms);
    snap.elapsed_ms = end_ms.saturating_sub(snap.started_at_ms);
    snap
}

#[derive(Clone)]
pub(crate) struct LeadAnalysisReporter {
    entry: Arc<LeadJobEntry>,
}

impl LeadAnalysisReporter {
    pub(crate) fn set_phase(&self, phase: &str, label: impl Into<String>) {
        let label_s = label.into();
        let now = now_epoch_ms();
        let mut st = self.entry.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.status != "running" {
            return;
        }
        st.phase = phase.to_string();
        st.phase_label = label_s.clone();
        st.updated_at_ms = now;
        if st.logs.len() >= MAX_LOG_ENTRIES_PER_JOB {
            st.logs.remove(0);
        }
        st.logs.push(LeadAnalysisLogEntry {
            ts_ms: now,
            phase: phase.to_string(),
            message: label_s,
        });
    }

    pub(crate) fn push_log(&self, phase: &str, message: impl Into<String>) {
        let msg = message.into();
        if msg.trim().is_empty() {
            return;
        }
        let now = now_epoch_ms();
        let mut st = self.entry.state.lock().unwrap_or_else(|e| e.into_inner());
        st.updated_at_ms = now;
        if st.logs.len() >= MAX_LOG_ENTRIES_PER_JOB {
            st.logs.remove(0);
        }
        st.logs.push(LeadAnalysisLogEntry {
            ts_ms: now,
            phase: phase.to_string(),
            message: msg,
        });
    }

    pub(crate) fn set_model(&self, model: impl Into<String>) {
        let m = model.into();
        if m.trim().is_empty() {
            return;
        }
        let mut st = self.entry.state.lock().unwrap_or_else(|e| e.into_inner());
        st.model = m.trim().to_string();
        st.updated_at_ms = now_epoch_ms();
    }

    pub(crate) fn set_session_id(&self, session_id: impl Into<String>) {
        let sid = session_id.into();
        let mut st = self.entry.state.lock().unwrap_or_else(|e| e.into_inner());
        st.session_id = sid.trim().to_string();
        st.updated_at_ms = now_epoch_ms();
    }

    pub(crate) fn session_id(&self) -> String {
        let st = self.entry.state.lock().unwrap_or_else(|e| e.into_inner());
        st.session_id.clone()
    }

    pub(crate) fn on_host_event(&self, event: HostChildTurnEvent) {
        let now = now_epoch_ms();
        let mut st = self.entry.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.status != "running" {
            return;
        }
        st.updated_at_ms = now;
        match event {
            HostChildTurnEvent::RuntimeInfo { provider, model } => {
                let resolved = if !model.trim().is_empty() {
                    model.trim().to_string()
                } else {
                    provider.trim().to_string()
                };
                if !resolved.is_empty() {
                    st.model = resolved;
                }
            }
            HostChildTurnEvent::ReasoningDelta(delta) => {
                append_tail_bounded(&mut st.reasoning_preview, &delta, MAX_PREVIEW_CHARS);
            }
            HostChildTurnEvent::TextDelta(delta) => {
                append_tail_bounded(&mut st.output_preview, &delta, MAX_PREVIEW_CHARS);
            }
            HostChildTurnEvent::ToolStarted {
                id,
                name,
                arguments,
            } => {
                let target = extract_tool_target_hint(&name, &arguments);
                let live_label = if target.is_empty() {
                    format!("主控正在调用只读工具 `{name}`…")
                } else {
                    format!("主控正在执行 `{name}`：{target}")
                };
                st.phase = "inspecting_code".to_string();
                st.phase_label = live_label;
                if let Some(existing) = st.tool_calls.iter_mut().find(|t| t.id == id) {
                    existing.name = name;
                    existing.target = target;
                    existing.status = "running".to_string();
                } else {
                    if st.tool_calls.len() >= MAX_TOOL_TRACES_PER_JOB {
                        st.tool_calls.remove(0);
                    }
                    st.tool_calls.push(LeadAnalysisToolTrace {
                        id,
                        name,
                        target,
                        status: "running".to_string(),
                        started_at_ms: now,
                        finished_at_ms: None,
                        duration_ms: None,
                        summary: String::new(),
                    });
                }
            }
            HostChildTurnEvent::ToolFinished { id, success } => {
                if let Some(tc) = st.tool_calls.iter_mut().find(|t| t.id == id) {
                    tc.status = if success { "done" } else { "error" }.to_string();
                    tc.finished_at_ms = Some(now);
                    if tc.duration_ms.is_none() {
                        tc.duration_ms = Some(now.saturating_sub(tc.started_at_ms));
                    }
                }
            }
            HostChildTurnEvent::ToolResult {
                id,
                name,
                output,
                success,
                duration_ms,
            } => {
                let summary = truncate_chars_safe(
                    output
                        .lines()
                        .map(str::trim)
                        .filter(|l| !l.is_empty())
                        .take(3)
                        .collect::<Vec<_>>()
                        .join(" · ")
                        .as_str(),
                    180,
                );
                if let Some(tc) = st.tool_calls.iter_mut().find(|t| t.id == id) {
                    tc.status = if success { "done" } else { "error" }.to_string();
                    tc.finished_at_ms = Some(now);
                    tc.duration_ms = Some(if duration_ms > 0 {
                        duration_ms
                    } else {
                        now.saturating_sub(tc.started_at_ms)
                    });
                    tc.summary = summary;
                } else {
                    if st.tool_calls.len() >= MAX_TOOL_TRACES_PER_JOB {
                        st.tool_calls.remove(0);
                    }
                    st.tool_calls.push(LeadAnalysisToolTrace {
                        id,
                        name,
                        target: String::new(),
                        status: if success { "done" } else { "error" }.to_string(),
                        started_at_ms: now.saturating_sub(duration_ms),
                        finished_at_ms: Some(now),
                        duration_ms: Some(duration_ms),
                        summary,
                    });
                }
            }
        }
    }

    pub(crate) fn as_host_observer(&self) -> HostChildTurnObserver {
        let rep = self.clone();
        Arc::new(move |ev| rep.on_host_event(ev))
    }

    pub(crate) fn finish_ok(&self, result: Value) {
        let now = now_epoch_ms();
        let mut st = self.entry.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.status == "cancelled" {
            return;
        }
        st.status = "completed".to_string();
        st.phase = "completed".to_string();
        st.phase_label = "主控已完成关联代码分析与智能体勾选".to_string();
        st.updated_at_ms = now;
        st.finished_at_ms = Some(now);
        st.elapsed_ms = now.saturating_sub(st.started_at_ms);
        st.result = Some(result);
        st.error.clear();
        if st.logs.len() >= MAX_LOG_ENTRIES_PER_JOB {
            st.logs.remove(0);
        }
        st.logs.push(LeadAnalysisLogEntry {
            ts_ms: now,
            phase: "completed".to_string(),
            message: "分析完成，已生成结构化勾选与指令方案".to_string(),
        });
    }

    pub(crate) fn finish_err(&self, err: impl Into<String>) {
        let now = now_epoch_ms();
        let err_s = err.into();
        let mut st = self.entry.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.status == "cancelled" {
            return;
        }
        st.status = "failed".to_string();
        st.phase = "failed".to_string();
        st.phase_label = "主控分析未通过".to_string();
        st.updated_at_ms = now;
        st.finished_at_ms = Some(now);
        st.elapsed_ms = now.saturating_sub(st.started_at_ms);
        st.error = err_s.clone();
        if st.logs.len() >= MAX_LOG_ENTRIES_PER_JOB {
            st.logs.remove(0);
        }
        st.logs.push(LeadAnalysisLogEntry {
            ts_ms: now,
            phase: "failed".to_string(),
            message: err_s,
        });
    }

    pub(crate) fn finish_cancelled(&self) {
        let now = now_epoch_ms();
        let mut st = self.entry.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.status == "completed" {
            return;
        }
        st.status = "cancelled".to_string();
        st.phase = "cancelled".to_string();
        st.phase_label = "已手动停止主控分析".to_string();
        st.updated_at_ms = now;
        st.finished_at_ms = Some(now);
        st.elapsed_ms = now.saturating_sub(st.started_at_ms);
        if st.error.is_empty() {
            st.error = "已手动停止主控分析".to_string();
        }
        if st.logs.len() >= MAX_LOG_ENTRIES_PER_JOB {
            st.logs.remove(0);
        }
        st.logs.push(LeadAnalysisLogEntry {
            ts_ms: now,
            phase: "cancelled".to_string(),
            message: "用户已中止本次主控分析".to_string(),
        });
    }
}

fn prune_finished_jobs(map: &mut HashMap<String, Arc<LeadJobEntry>>) {
    let mut finished: Vec<(String, u64)> = map
        .iter()
        .filter_map(|(id, e)| {
            let st = e.state.lock().unwrap_or_else(|err| err.into_inner());
            (st.status != "running").then_some((id.clone(), st.updated_at_ms))
        })
        .collect();
    if finished.len() <= MAX_RETAINED_FINISHED_JOBS {
        return;
    }
    finished.sort_by_key(|(_, ts)| *ts);
    let to_drop = finished.len() - MAX_RETAINED_FINISHED_JOBS;
    for (id, _) in finished.into_iter().take(to_drop) {
        map.remove(&id);
    }
}

fn cancel_entry(entry: &Arc<LeadJobEntry>) {
    entry.cancel.cancel();
    let sid_to_stop = {
        let now = now_epoch_ms();
        let mut st = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.status == "running" {
            st.status = "cancelled".to_string();
            st.phase = "cancelled".to_string();
            st.phase_label = "已手动停止主控分析".to_string();
            st.updated_at_ms = now;
            st.finished_at_ms = Some(now);
            st.elapsed_ms = now.saturating_sub(st.started_at_ms);
            st.error = "已手动停止主控分析".to_string();
            st.logs.push(LeadAnalysisLogEntry {
                ts_ms: now,
                phase: "cancelled".to_string(),
                message: "已收到停止指令，正在中止主控只读勘察".to_string(),
            });
        }
        st.session_id.clone()
    };
    if !sid_to_stop.is_empty() {
        let host = Arc::clone(&entry.host);
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                let _ = host
                    .stop_session(&sid_to_stop, Duration::from_secs(5))
                    .await;
            });
        }
    }
}

pub(crate) fn create_lead_analysis_job(
    host: Arc<dyn TeamHost>,
    kind: &str,
    scope_key: &str,
    run_id: &str,
    title: &str,
    model: &str,
) -> (
    LeadAnalysisJobSnapshot,
    LeadAnalysisReporter,
    CancellationToken,
) {
    let now = now_epoch_ms();
    let job_id = new_team_id("ljob");
    let cancel = CancellationToken::new();
    let snap = LeadAnalysisJobSnapshot {
        job_id: job_id.clone(),
        kind: kind.to_string(),
        scope_key: scope_key.to_string(),
        run_id: run_id.to_string(),
        title: title.to_string(),
        status: "running".to_string(),
        phase: "init".to_string(),
        phase_label: "正在准备主控分析上下文与关联项目目录…".to_string(),
        model: model.trim().to_string(),
        session_id: String::new(),
        started_at_ms: now,
        updated_at_ms: now,
        finished_at_ms: None,
        elapsed_ms: 0,
        reasoning_preview: String::new(),
        output_preview: String::new(),
        tool_calls: Vec::new(),
        logs: vec![LeadAnalysisLogEntry {
            ts_ms: now,
            phase: "init".to_string(),
            message: format!("已启动后台主控分析作业（{title}）"),
        }],
        result: None,
        error: String::new(),
    };
    let entry = Arc::new(LeadJobEntry {
        state: Mutex::new(snap.clone()),
        cancel: cancel.clone(),
        host,
    });

    let mut replaced: Vec<Arc<LeadJobEntry>> = Vec::new();
    {
        let mut reg = job_registry().lock().unwrap_or_else(|e| e.into_inner());
        for existing in reg.values() {
            let is_same_running = {
                let st = existing.state.lock().unwrap_or_else(|e| e.into_inner());
                st.status == "running" && st.scope_key == scope_key
            };
            if is_same_running {
                replaced.push(Arc::clone(existing));
            }
        }
        reg.insert(job_id, Arc::clone(&entry));
        prune_finished_jobs(&mut reg);
    }
    for old in replaced {
        cancel_entry(&old);
    }

    (snap, LeadAnalysisReporter { entry }, cancel)
}

pub(crate) fn get_lead_analysis_job(job_id: &str) -> Option<LeadAnalysisJobSnapshot> {
    let reg = job_registry().lock().unwrap_or_else(|e| e.into_inner());
    reg.get(job_id.trim()).map(|e| snapshot_with_elapsed(e))
}

pub(crate) fn get_latest_lead_analysis_by_scope(
    scope_key: &str,
) -> Option<LeadAnalysisJobSnapshot> {
    let key = scope_key.trim();
    if key.is_empty() {
        return None;
    }
    let reg = job_registry().lock().unwrap_or_else(|e| e.into_inner());
    reg.values()
        .map(|e| snapshot_with_elapsed(e))
        .filter(|s| s.scope_key == key)
        .max_by_key(|s| (s.status == "running", s.updated_at_ms))
}

pub(crate) fn list_lead_analysis_jobs() -> Vec<LeadAnalysisJobSnapshot> {
    let reg = job_registry().lock().unwrap_or_else(|e| e.into_inner());
    let mut list: Vec<LeadAnalysisJobSnapshot> =
        reg.values().map(|e| snapshot_with_elapsed(e)).collect();
    list.sort_by(|a, b| {
        let a_run = a.status == "running";
        let b_run = b.status == "running";
        b_run
            .cmp(&a_run)
            .then_with(|| b.updated_at_ms.cmp(&a.updated_at_ms))
    });
    list
}

pub(crate) fn list_lead_analysis_jobs_for_run(run_id: &str) -> Vec<LeadAnalysisJobSnapshot> {
    let rid = run_id.trim();
    if rid.is_empty() {
        return Vec::new();
    }
    let reg = job_registry().lock().unwrap_or_else(|e| e.into_inner());
    let mut list: Vec<LeadAnalysisJobSnapshot> = reg
        .values()
        .map(|e| snapshot_with_elapsed(e))
        .filter(|s| {
            s.run_id == rid
                || s.scope_key == format!("planning:{rid}")
                || s.scope_key == format!("revision:{rid}")
                || s.scope_key == format!("incremental:{rid}")
                || s.scope_key == format!("draft:{rid}")
        })
        .collect();
    list.sort_by(|a, b| {
        let a_run = a.status == "running";
        let b_run = b.status == "running";
        b_run
            .cmp(&a_run)
            .then_with(|| b.updated_at_ms.cmp(&a.updated_at_ms))
    });
    list
}

pub(crate) fn cancel_lead_analysis_jobs_for_run(run_id: &str) {
    let rid = run_id.trim();
    if rid.is_empty() {
        return;
    }
    let targets: Vec<Arc<LeadJobEntry>> = {
        let reg = job_registry().lock().unwrap_or_else(|e| e.into_inner());
        reg.values()
            .filter(|e| {
                let st = e.state.lock().unwrap_or_else(|err| err.into_inner());
                st.status == "running"
                    && (st.run_id == rid
                        || st.scope_key == format!("planning:{rid}")
                        || st.scope_key == format!("revision:{rid}")
                        || st.scope_key == format!("incremental:{rid}")
                        || st.scope_key == format!("draft:{rid}"))
            })
            .cloned()
            .collect()
    };
    for entry in targets {
        cancel_entry(&entry);
    }
}

pub(crate) fn cancel_lead_analysis_job(job_id: &str) -> Option<LeadAnalysisJobSnapshot> {
    let entry = {
        let reg = job_registry().lock().unwrap_or_else(|e| e.into_inner());
        reg.get(job_id.trim()).cloned()
    }?;
    cancel_entry(&entry);
    Some(snapshot_with_elapsed(&entry))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::{HostChildTurnRequest, HostModelInfo, HostProjectInfo};
    use std::path::{Path, PathBuf};

    struct NoopHost;

    #[async_trait::async_trait]
    impl TeamHost for NoopHost {
        async fn current_working_dir(&self) -> PathBuf {
            PathBuf::from(".")
        }
        fn list_projects(&self) -> Vec<HostProjectInfo> {
            Vec::new()
        }
        fn hash_path(&self, _path: &Path) -> String {
            "h".to_string()
        }
        fn list_models(&self) -> (String, Vec<HostModelInfo>) {
            ("gpt-5".to_string(), Vec::new())
        }
        async fn run_child_turn(
            &self,
            _req: HostChildTurnRequest,
            _cancel: CancellationToken,
        ) -> Result<(String, Vec<String>), String> {
            Ok((String::new(), Vec::new()))
        }
    }

    #[test]
    fn lead_job_records_tool_traces_reasoning_and_cancels_cleanly() {
        let host: Arc<dyn TeamHost> = Arc::new(NoopHost);
        let scope = format!("revision:test_{}", uuid::Uuid::new_v4().simple());
        let (snap, rep, cancel) =
            create_lead_analysis_job(host, "revision", &scope, "r_1", "返工评估", "gpt-5");
        assert_eq!(snap.status, "running");

        rep.on_host_event(HostChildTurnEvent::ToolStarted {
            id: "c1".into(),
            name: "grep".into(),
            arguments: r#"{"pattern":"OrderController","path":"D:/work/JAVA"}"#.into(),
        });
        rep.on_host_event(HostChildTurnEvent::ReasoningDelta(
            "先检查 OrderController".into(),
        ));
        rep.on_host_event(HostChildTurnEvent::ToolResult {
            id: "c1".into(),
            name: "grep".into(),
            output: "OrderController.java:42".into(),
            success: true,
            duration_ms: 120,
        });

        let mid = get_lead_analysis_job(&snap.job_id).expect("job exists");
        assert_eq!(mid.tool_calls.len(), 1);
        assert_eq!(mid.tool_calls[0].name, "grep");
        assert!(mid.tool_calls[0].target.contains("OrderController"));
        assert_eq!(mid.tool_calls[0].status, "done");
        assert_eq!(mid.tool_calls[0].duration_ms, Some(120));
        assert!(mid.reasoning_preview.contains("OrderController"));

        let cancelled = cancel_lead_analysis_job(&snap.job_id).expect("cancelled");
        assert!(cancel.is_cancelled());
        assert_eq!(cancelled.status, "cancelled");
    }

    #[test]
    fn lead_jobs_for_run_lists_planning_job_and_cancels_by_run_id() {
        let host: Arc<dyn TeamHost> = Arc::new(NoopHost);
        let rid = format!("run_plan_{}", uuid::Uuid::new_v4().simple());
        let scope = format!("planning:{rid}");
        let (snap, rep, cancel) = create_lead_analysis_job(
            host,
            "planning",
            &scope,
            &rid,
            "需求拆单 · 出差表单",
            "gpt-5",
        );
        rep.set_session_id("team_lead_plan_abc123");
        assert_eq!(rep.session_id(), "team_lead_plan_abc123");

        let list = list_lead_analysis_jobs_for_run(&rid);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].job_id, snap.job_id);
        assert_eq!(list[0].kind, "planning");
        assert_eq!(list[0].session_id, "team_lead_plan_abc123");

        cancel_lead_analysis_jobs_for_run(&rid);
        assert!(cancel.is_cancelled());
        let after = list_lead_analysis_jobs_for_run(&rid);
        assert_eq!(after[0].status, "cancelled");
    }
}
