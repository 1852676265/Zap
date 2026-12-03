//! 宿主运行时抽象契约（`TeamHost`），让 `zap-agent-teams` 与 `zap-daemon` 内部状态彻底解耦。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio_util::sync::CancellationToken;
use zap_coding::{CodingProviderFactory, DefaultCodingProviderFactory};
use zap_config::Config;
use zap_kernel::message::Message;

#[derive(Clone, Debug)]
pub struct HostProjectInfo {
    pub hash: String,
    pub name: String,
    pub working_dir: PathBuf,
    pub session_count: usize,
}

#[derive(Clone, Debug)]
pub struct HostModelInfo {
    pub name: String,
    pub model: String,
    pub is_default: bool,
}

#[derive(Clone, Debug)]
pub struct HostChildTurnRequest {
    pub message: String,
    pub working_dir: PathBuf,
    pub provider: Option<String>,
    pub session_id: String,
    pub images: Vec<(String, String)>,
    pub extra_system_append: Option<String>,
    pub session_title: Option<String>,
}

/// 子会话实时执行轨迹事件（供主控异步分析作业向前端实时推送工具调用、思考片段与阶段状态）。
#[derive(Clone, Debug)]
pub enum HostChildTurnEvent {
    RuntimeInfo {
        provider: String,
        model: String,
    },
    ReasoningDelta(String),
    TextDelta(String),
    ToolStarted {
        id: String,
        name: String,
        arguments: String,
    },
    ToolFinished {
        id: String,
        success: bool,
    },
    ToolResult {
        id: String,
        name: String,
        output: String,
        success: bool,
        duration_ms: u64,
    },
}

pub type HostChildTurnObserver = Arc<dyn Fn(HostChildTurnEvent) + Send + Sync>;

#[async_trait::async_trait]
pub trait TeamHost: Send + Sync + 'static {
    async fn current_working_dir(&self) -> PathBuf;
    fn list_projects(&self) -> Vec<HostProjectInfo>;
    fn hash_path(&self, path: &Path) -> String;
    fn list_models(&self) -> (String, Vec<HostModelInfo>);
    async fn run_child_turn(
        &self,
        req: HostChildTurnRequest,
        cancel: CancellationToken,
    ) -> Result<(String, Vec<String>), String>;
    /// 带实时事件观察者的子会话执行入口（默认回退到 `run_child_turn`，不破坏测试桩）。
    async fn run_child_turn_observed(
        &self,
        req: HostChildTurnRequest,
        cancel: CancellationToken,
        _observer: Option<HostChildTurnObserver>,
    ) -> Result<(String, Vec<String>), String> {
        self.run_child_turn(req, cancel).await
    }
    async fn is_session_busy(&self, _session_id: &str) -> bool {
        false
    }
    /// 主动停止并等待指定子会话退出活跃态（供暂停/终止任务单或超时收尾时避免立即重入触发 SessionBusy）。
    async fn stop_session(&self, _session_id: &str, _timeout: std::time::Duration) -> bool {
        true
    }
    fn load_session_messages(
        &self,
        _session_id: &str,
        _working_dir: &Path,
    ) -> Result<Vec<Message>, String> {
        Err("当前宿主未启用原生会话快照读取".to_string())
    }
    /// 安全删除一个已不再使用的团队历史子会话（返回 `Ok(true)` 表示已删除，`Ok(false)` 表示不存在或跳过）。
    async fn delete_session(
        &self,
        _session_id: &str,
        _project_hash: Option<&str>,
    ) -> Result<bool, String> {
        Ok(false)
    }
}

pub(crate) fn load_config() -> Result<Config, String> {
    let path = Config::default_path();
    match Config::load(&path) {
        Ok(config) => Ok(config),
        Err(e) => {
            let is_missing = e.chain().any(|cause| {
                cause
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
            });
            if is_missing {
                Ok(Config::default())
            } else {
                Err(format!("Failed to load config: {:#}", e))
            }
        }
    }
}

pub(crate) fn coding_provider_factory() -> Arc<dyn CodingProviderFactory> {
    Arc::new(DefaultCodingProviderFactory::new(
        zap_auth::JEIKCODE_USER_AGENT,
    ))
}
