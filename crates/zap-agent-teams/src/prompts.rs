//! `zap-agent-teams` 全角色提示词模板注册中心、目录特征感知器与单遍安全渲染器。
//!
//! 优先级顺序（高 -> 低）：
//! 1. 单成员级完整覆写（`TeamTask.custom_prompt`，非空时直接生效）
//! 2. 本单级角色覆写（`TeamRun.prompt_overrides[template_id]`）
//! 3. 全局提示词模板（`TeamGlobalConfig.prompt_templates[template_id]`）
//! 4. 内置默认模板（`PROMPT_REGISTRY`）

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use serde::Serialize;

use super::types::{
    format_confirmed_clarifications, truncate_chars_safe, TeamContract, TeamProjectPreset, TeamRun,
    TeamTask,
};

pub const TPL_LEAD_PLANNER_PIPELINE: &str = "lead_planner_pipeline";
pub const TPL_LEAD_PLANNER_TRIAGE: &str = "lead_planner_triage";
pub const TPL_LEAD_INTERFACE_SPEC: &str = "lead_interface_spec";
pub const TPL_SQL_DESIGN_INITIAL: &str = "sql_design_initial";
pub const TPL_SQL_DESIGN_REVISE: &str = "sql_design_revise";
pub const TPL_SYS_GUARD_READONLY: &str = "sys_guard_readonly";
pub const TPL_SYS_GUARD_COLLAB: &str = "sys_guard_collab";
pub const TPL_WORKER_PIPELINE: &str = "worker_pipeline";
pub const TPL_WORKER_TRIAGE: &str = "worker_triage";
pub const TPL_WORKER_REVISION: &str = "worker_revision";
pub const TPL_MEMBER_NOTE: &str = "member_note";
pub const TPL_VERIFIER_GATE: &str = "verifier_gate";
pub const TPL_WORKER_REPAIR: &str = "worker_repair";
pub const TPL_TRIAGE_SYNTHESIS: &str = "triage_synthesis";
pub const TPL_PEER_CONSULTATION: &str = "peer_consultation";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PromptDomainScope {
    None,
    Sql,
    Member,
    Peer,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptTemplateMeta {
    pub id: &'static str,
    pub group: &'static str,
    pub domain_scope: PromptDomainScope,
    pub group_label: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub placeholders: &'static [&'static str],
    pub default_template: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum DirProfileKind {
    Missing,
    Empty,
    SqlOnly,
    Codebase,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DirProfile {
    pub kind: DirProfileKind,
    pub working_dir: String,
    pub sql_count: usize,
    pub code_count: usize,
    pub scanned_files: usize,
    pub scanned_dirs: usize,
    pub truncated: bool,
    pub sample_sql_files: Vec<String>,
    pub sample_code_files: Vec<String>,
}

fn domain_label(domain: &str) -> &str {
    match domain {
        "sql" => "SQL",
        "backend" => "Backend",
        "frontend" => "Frontend",
        "mobile" => "Mobile",
        "qa" => "QA",
        "general" => "General",
        other => other,
    }
}

impl DirProfile {
    pub fn to_hint(&self) -> String {
        let dir_label = if self.working_dir.is_empty() {
            "(unspecified)"
        } else {
            &self.working_dir
        };
        match self.kind {
            DirProfileKind::Missing => {
                format!("Dir `{dir_label}`: unavailable/missing; do not assume repo structure.")
            }
            DirProfileKind::Empty if self.scanned_files == 0 && !self.truncated => {
                format!("Dir `{dir_label}`: empty (0 files); design from requirements & memory.")
            }
            DirProfileKind::Empty => format!(
                "Dir `{dir_label}`: no SQL/source in sample (scanned {}, does not establish entire dir is empty).",
                self.scanned_files
            ),
            DirProfileKind::SqlOnly => format!(
                "Dir `{dir_label}`: SQL-only (observed SQL: {}; samples: [{}]). Read SQL scripts only; do not assume app source.",
                self.sql_count,
                self.sample_sql_files.join(", ")
            ),
            DirProfileKind::Codebase => {
                let samples: Vec<String> = self
                    .sample_code_files
                    .iter()
                    .chain(self.sample_sql_files.iter())
                    .take(6)
                    .cloned()
                    .collect();
                format!(
                    "Dir `{dir_label}`: codebase (observed SQL: {}, source: {}; samples: [{}]).",
                    self.sql_count,
                    self.code_count,
                    samples.join(", ")
                )
            }
        }
    }
}

pub(crate) fn extract_compact_sql_ddl(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut blocks = Vec::new();
    let lower = trimmed.to_ascii_lowercase();
    let mut offset = 0usize;
    while let Some(rel_start) = lower[offset..].find("```sql") {
        let fence_start = offset + rel_start + 6;
        if let Some(rel_end) = trimmed[fence_start..].find("```") {
            let block = trimmed[fence_start..fence_start + rel_end].trim();
            if !block.is_empty() {
                blocks.push(block.to_string());
            }
            offset = fence_start + rel_end + 3;
        } else {
            break;
        }
    }
    if !blocks.is_empty() {
        return blocks.join("\n\n");
    }
    let sql_lines: Vec<&str> = trimmed
        .lines()
        .filter(|line| {
            let t = line.trim();
            let u = t.to_ascii_uppercase();
            u.starts_with("CREATE ")
                || u.starts_with("ALTER ")
                || u.starts_with("COMMENT ON ")
                || u.starts_with("INSERT INTO ")
                || u.starts_with("DROP ")
                || (!t.starts_with('#')
                    && !t.starts_with('|')
                    && (t.ends_with(',') || t.ends_with(';') || t == ");"))
        })
        .collect();
    if sql_lines.len() >= 3 {
        sql_lines.join("\n")
    } else {
        trimmed.to_string()
    }
}

fn collapse_blank_lines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut blank_run = 0usize;
    for line in text.lines() {
        if line.trim().is_empty() {
            blank_run += 1;
            if blank_run <= 1 && !out.is_empty() {
                out.push('\n');
            }
        } else {
            blank_run = 0;
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(line.trim_end());
        }
    }
    out.trim().to_string()
}

/// Bounded read-only sample: depth 3, 400 files, 100 directories, 1000 entries per directory.
/// Symlinks are not followed; kinds describe observations, not exhaustive absence proofs.
pub fn inspect_dir_profile(dir: &Path) -> DirProfile {
    let dir_str = super::types::path_to_clean_str(dir);
    if dir.as_os_str().is_empty()
        || std::fs::symlink_metadata(dir)
            .map(|m| !m.is_dir() || m.file_type().is_symlink())
            .unwrap_or(true)
        || dir.ancestors().any(|p| {
            !p.as_os_str().is_empty()
                && std::fs::symlink_metadata(p)
                    .map(|m| m.file_type().is_symlink())
                    .unwrap_or(false)
        })
    {
        return DirProfile {
            kind: DirProfileKind::Missing,
            working_dir: dir_str,
            sql_count: 0,
            code_count: 0,
            scanned_files: 0,
            scanned_dirs: 0,
            truncated: false,
            sample_sql_files: Vec::new(),
            sample_code_files: Vec::new(),
        };
    }

    let mut sql_count = 0usize;
    let mut code_count = 0usize;
    let mut sample_sql_files = Vec::new();
    let mut sample_code_files = Vec::new();
    let mut visited = 0usize;
    let mut scanned_dirs = 0usize;
    let mut truncated = false;
    let mut stack = vec![(dir.to_path_buf(), 0usize)];

    while let Some((cur, depth)) = stack.pop() {
        if visited >= 400 || scanned_dirs >= 100 {
            truncated = true;
            break;
        }
        scanned_dirs += 1;
        let Ok(entries) = std::fs::read_dir(&cur) else {
            truncated = true;
            continue;
        };
        // Never select a nondeterministic prefix of readdir. Oversized directories
        // are omitted entirely, with an explicit incomplete flag.
        let mut sorted = Vec::new();
        let mut entry_count = 0;
        for entry in entries.take(1001) {
            entry_count += 1;
            match entry {
                Ok(entry) => sorted.push(entry),
                Err(_) => truncated = true,
            }
        }
        if entry_count > 1000 {
            truncated = true;
            continue;
        }
        sorted.sort_by_key(|entry| entry.file_name());
        let mut children = Vec::new();
        for entry in sorted {
            if visited >= 400 {
                truncated = true;
                break;
            }
            let p = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.')
                || matches!(
                    name.as_str(),
                    "node_modules" | "target" | "dist" | "build" | "vendor" | "__pycache__"
                )
            {
                continue;
            }
            let Ok(file_type) = entry.file_type() else {
                truncated = true;
                continue;
            };
            if file_type.is_symlink() {
                truncated = true;
                continue;
            }
            if file_type.is_dir() {
                if depth < 3 && scanned_dirs + stack.len() + children.len() < 100 {
                    children.push((p, depth + 1));
                } else {
                    truncated = true;
                }
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            visited += 1;
            let rel = p
                .strip_prefix(dir)
                .unwrap_or(&p)
                .to_string_lossy()
                .replace('\\', "/");
            let ext = p
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if ext == "sql" {
                sql_count += 1;
                if sample_sql_files.len() < 8 {
                    sample_sql_files.push(rel);
                }
            } else if matches!(
                ext.as_str(),
                "java"
                    | "kt"
                    | "rs"
                    | "go"
                    | "py"
                    | "ts"
                    | "tsx"
                    | "js"
                    | "jsx"
                    | "vue"
                    | "cs"
                    | "php"
                    | "rb"
                    | "xml"
                    | "prisma"
                    | "graphql"
            ) || matches!(
                name.as_str(),
                "pom.xml" | "Cargo.toml" | "package.json" | "go.mod" | "build.gradle"
            ) {
                code_count += 1;
                if sample_code_files.len() < 8 {
                    sample_code_files.push(rel);
                }
            }
        }
        stack.extend(children.into_iter().rev());
    }
    sample_sql_files.sort();
    sample_code_files.sort();

    let kind = if code_count > 0 {
        DirProfileKind::Codebase
    } else if sql_count > 0 {
        DirProfileKind::SqlOnly
    } else {
        DirProfileKind::Empty
    };

    DirProfile {
        kind,
        working_dir: dir_str,
        sql_count,
        code_count,
        scanned_files: visited,
        scanned_dirs,
        truncated,
        sample_sql_files,
        sample_code_files,
    }
}

fn extract_quoted_arg(line: &str, marker: &str) -> Option<String> {
    let idx = line.find(marker)?;
    let rest = &line[idx + marker.len()..];
    let q_idx = rest.find(['"', '\''])?;
    let quote = rest.as_bytes()[q_idx] as char;
    let inner = &rest[q_idx + 1..];
    let end_idx = inner.find(quote)?;
    let val = inner[..end_idx].trim();
    (!val.is_empty() && val.len() <= 96).then(|| val.to_string())
}

fn read_bounded_utf8(path: &Path, max_bytes: usize) -> Option<String> {
    use std::io::Read;
    let file = std::fs::File::open(path).ok()?;
    let mut buf = Vec::with_capacity(max_bytes.min(16384));
    file.take(max_bytes as u64).read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// 快速只读勘察真实仓库的技术栈、Controller 路由风格、统一响应包装类、权限标识与表前缀惯例。
pub fn inspect_repo_conventions(dir: &Path) -> String {
    let profile = inspect_dir_profile(dir);
    if matches!(
        profile.kind,
        DirProfileKind::Missing | DirProfileKind::Empty
    ) {
        return profile.to_hint();
    }

    let mut stack_tags: Vec<&'static str> = Vec::new();
    let mut route_samples: Vec<String> = Vec::new();
    let mut response_wrappers: Vec<&'static str> = Vec::new();
    let mut perm_samples: Vec<String> = Vec::new();
    let mut fe_api_styles: Vec<&'static str> = Vec::new();
    let mut table_samples: Vec<String> = Vec::new();

    if let Some(pom) = read_bounded_utf8(&dir.join("pom.xml"), 24576) {
        let low = pom.to_ascii_lowercase();
        if low.contains("spring-boot") {
            stack_tags.push("SpringBoot");
        } else if low.contains("org.springframework") {
            stack_tags.push("Spring/SSM");
        }
        if low.contains("struts") {
            stack_tags.push("Struts");
        }
        if low.contains("mybatis-plus") {
            stack_tags.push("MyBatis-Plus");
        } else if low.contains("mybatis") {
            stack_tags.push("MyBatis");
        }
        if low.contains("dmjdbcdriver") || low.contains("com.dameng") {
            stack_tags.push("DM8(Dameng)");
        } else if low.contains("ojdbc") {
            stack_tags.push("Oracle");
        } else if low.contains("mysql-connector") {
            stack_tags.push("MySQL");
        } else if low.contains("postgresql") {
            stack_tags.push("PostgreSQL");
        }
        if low.contains("shiro") {
            stack_tags.push("Shiro");
        } else if low.contains("spring-security") {
            stack_tags.push("SpringSecurity");
        }
    }

    if let Some(pkg) = read_bounded_utf8(&dir.join("package.json"), 16384) {
        let low = pkg.to_ascii_lowercase();
        if low.contains("\"vue\"") {
            stack_tags.push("Vue");
        }
        if low.contains("\"react\"") {
            stack_tags.push("React");
        }
        if low.contains("element-plus") {
            stack_tags.push("ElementPlus");
        } else if low.contains("element-ui") {
            stack_tags.push("ElementUI");
        }
        if low.contains("ant-design") || low.contains("\"antd\"") {
            stack_tags.push("AntD");
        }
        if low.contains("layui") {
            stack_tags.push("Layui");
        }
        if low.contains("jquery") {
            stack_tags.push("jQuery");
        }
        if low.contains("@dcloudio/uni-") || low.contains("uni-app") {
            stack_tags.push("uni-app");
        }
    }

    if dir.join("Cargo.toml").is_file() {
        stack_tags.push("Rust");
    }
    if dir.join("go.mod").is_file() {
        stack_tags.push("Go");
    }

    // 额外定向采样深层目录中的 Controller / Action / API / HTML / Mapper 代表文件（最多走访 250 个文件，深度 6）
    let mut candidate_files: Vec<std::path::PathBuf> = Vec::new();
    let mut walk_stack = vec![(dir.to_path_buf(), 0usize)];
    let mut visited = 0usize;
    while let Some((cur, depth)) = walk_stack.pop() {
        if visited >= 250 || candidate_files.len() >= 14 {
            break;
        }
        let Ok(entries) = std::fs::read_dir(&cur) else {
            continue;
        };
        let mut sorted: Vec<_> = entries.take(300).flatten().collect();
        sorted.sort_by_key(|e| e.file_name());
        for entry in sorted {
            if visited >= 250 || candidate_files.len() >= 14 {
                break;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.')
                || matches!(
                    name.as_str(),
                    "node_modules" | "target" | "dist" | "build" | "vendor" | "__pycache__"
                )
            {
                continue;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let p = entry.path();
            if ft.is_dir() {
                if depth < 6 {
                    walk_stack.push((p, depth + 1));
                }
                continue;
            }
            if !ft.is_file() {
                continue;
            }
            visited += 1;
            let low = name.to_ascii_lowercase();
            let interesting = low.contains("controller")
                || low.contains("action")
                || low.contains("handler")
                || low.contains("router")
                || low.contains("mapper")
                || low.contains("api")
                || low.ends_with(".vue")
                || low.ends_with(".html")
                || low.ends_with(".sql");
            if interesting {
                candidate_files.push(p);
            }
        }
    }

    for file_path in candidate_files.iter().take(12) {
        let Some(text) = read_bounded_utf8(file_path, 16384) else {
            continue;
        };
        let low_name = file_path
            .file_name()
            .map(|n| n.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        if low_name.ends_with(".html") && text.contains("layui") && !stack_tags.contains(&"Layui") {
            stack_tags.push("Layui");
        }
        if low_name.ends_with(".html")
            && (text.contains("$.ajax") || text.contains("jQuery"))
            && !stack_tags.contains(&"jQuery")
        {
            stack_tags.push("jQuery");
        }

        for wrapper in [
            "AjaxResult",
            "TableDataInfo",
            "JsonResult",
            "RestResult",
            "ApiResponse",
            "PageInfo<",
            "Result<",
            "R<",
        ] {
            if text.contains(wrapper) {
                let clean_w = wrapper.trim_end_matches('<');
                if !response_wrappers.contains(&clean_w) && response_wrappers.len() < 4 {
                    response_wrappers.push(clean_w);
                }
            }
        }

        if text.contains("$.ajax") && !fe_api_styles.contains(&"$.ajax") {
            fe_api_styles.push("$.ajax");
        }
        if text.contains("request({") && !fe_api_styles.contains(&"request({...})") {
            fe_api_styles.push("request({...})");
        }
        if text.contains("axios.") && !fe_api_styles.contains(&"axios") {
            fe_api_styles.push("axios");
        }
        if text.contains("uni.request") && !fe_api_styles.contains(&"uni.request") {
            fe_api_styles.push("uni.request");
        }

        for line in text.lines() {
            let trimmed = line.trim();
            if route_samples.len() < 4 {
                for ann in [
                    "@RequestMapping",
                    "@GetMapping",
                    "@PostMapping",
                    "@PutMapping",
                    "@DeleteMapping",
                ] {
                    if let Some(val) = extract_quoted_arg(trimmed, ann) {
                        if !route_samples.contains(&val) {
                            route_samples.push(val);
                        }
                    }
                }
            }
            if perm_samples.len() < 3 {
                for pann in ["@RequiresPermissions", "@PreAuthorize", "hasPermi"] {
                    if let Some(val) = extract_quoted_arg(trimmed, pann) {
                        if !perm_samples.contains(&val) {
                            perm_samples.push(val);
                        }
                    }
                }
            }
            if table_samples.len() < 4 {
                if let Some(tbl) = extract_quoted_arg(trimmed, "@TableName") {
                    if !table_samples.contains(&tbl) {
                        table_samples.push(tbl);
                    }
                } else {
                    let upper = trimmed.to_ascii_uppercase();
                    for kw in ["CREATE TABLE ", "ALTER TABLE ", "INTO "] {
                        if let Some(pos) = upper.find(kw) {
                            let after = trimmed[pos + kw.len()..].trim_start();
                            let token: String = after
                                .trim_start_matches("IF NOT EXISTS ")
                                .chars()
                                .take_while(|c| {
                                    c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '"' | '`')
                                })
                                .collect();
                            let cleaned = token.trim_matches(['"', '`', '.']).to_string();
                            if cleaned.len() >= 3
                                && cleaned.contains('_')
                                && !table_samples.contains(&cleaned)
                            {
                                table_samples.push(cleaned);
                            }
                        }
                    }
                }
            }
        }
    }

    let mut details = vec![profile.to_hint()];
    if !stack_tags.is_empty() {
        details.push(format!("  Stack: {}", stack_tags.join(", ")));
    }
    if !route_samples.is_empty() || !response_wrappers.is_empty() {
        details.push(format!(
            "  Observed Backend Conventions: routes={:?}, responseWrappers={:?}",
            route_samples, response_wrappers
        ));
    }
    if !perm_samples.is_empty() {
        details.push(format!("  Observed Permissions: {:?}", perm_samples));
    }
    if !fe_api_styles.is_empty() {
        details.push(format!(
            "  Observed Frontend HTTP Style: {}",
            fe_api_styles.join(", ")
        ));
    }
    if !table_samples.is_empty() {
        details.push(format!(
            "  Observed Table Naming Samples: {:?}",
            table_samples
        ));
    }
    details.join("\n")
}

/// 单遍占位符替换（绝不对已替换值二次扫描，确保 Vue `{{ item }}` 等内容不会被误替换）。
pub fn render_template_single_pass(template: &str, vars: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len() + 256);
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after_open = &rest[start + 2..];
        if let Some(end_rel) = after_open.find("}}") {
            let key_raw = &after_open[..end_rel];
            let key = key_raw.trim();
            let valid_key = !key.is_empty()
                && key.len() <= 48
                && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            if valid_key {
                if let Some((_, val)) = vars.iter().find(|(k, _)| *k == key) {
                    out.push_str(val);
                    rest = &after_open[end_rel + 2..];
                    continue;
                }
            }
            out.push_str(&rest[start..start + 2 + end_rel + 2]);
            rest = &after_open[end_rel + 2..];
            continue;
        }
        out.push_str("{{");
        rest = after_open;
    }
    out.push_str(rest);
    out
}

pub fn get_prompt_meta(template_id: &str) -> Option<&'static PromptTemplateMeta> {
    PROMPT_REGISTRY.iter().find(|m| m.id == template_id)
}

pub fn list_prompt_metas() -> &'static [PromptTemplateMeta] {
    PROMPT_REGISTRY
}

/// 按优先级解析有效模板文本及其来源标记：`run_override` > `global_template` > `default`。
pub fn resolve_effective_template(
    template_id: &str,
    domain_hint: Option<&str>,
    run_overrides: Option<&BTreeMap<String, String>>,
    global_templates: &BTreeMap<String, String>,
) -> (String, &'static str) {
    let domain_key = domain_hint
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|d| format!("{template_id}:{d}"));

    if let Some(ov) = run_overrides {
        if let Some(dk) = domain_key.as_deref() {
            if let Some(v) = ov
                .get(dk)
                .map(String::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                return (v.to_string(), "run_override");
            }
        }
        if let Some(v) = ov
            .get(template_id)
            .map(String::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            return (v.to_string(), "run_override");
        }
    }

    if let Some(dk) = domain_key.as_deref() {
        if let Some(v) = global_templates
            .get(dk)
            .map(String::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            return (v.to_string(), "global_template");
        }
    }
    if let Some(v) = global_templates
        .get(template_id)
        .map(String::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        return (v.to_string(), "global_template");
    }

    let def = get_prompt_meta(template_id)
        .map(|m| m.default_template)
        .unwrap_or("");
    (def.to_string(), "default")
}

const DEFAULT_LEAD_PLANNER_PIPELINE: &str = r#"You are the Lead Controller. Your two core jobs are:
1. Analyze the user's requirement grounded in the actual code of the linked project repositories (use read-only inspection tools `code_explore`/`grep`/`glob`/`read` on the linked project directories when available; NEVER edit files or run commands).
2. Based on the analyzed requirement, select/check ONLY the affected projects/roles AND bind the best matching specialist `agent_id` from Available Agents.

Rules:
- `requires_db`: true if DB schema/table/column/DDL changes are needed; when true, include a dedicated read-only `domain: "sql"` task in wave 1 (`depends_on: []`) bound to the SQL specialist `agent_id` to deliver executable DDL/DML to the SQL panel instead of mixing SQL into backend tasks.
- Include each linked project or needed specialist (`sql`, `backend`, `frontend`, `mobile`, `qa`): set `selected: true` ONLY for projects/agents that ACTUALLY need to change for this requirement, and `selected: false` for unaffected ones.
- For every task, pick the best matching `agent_id` from Available Agents (or `""` if none matches).
- Keep `depends_on: []` for tasks that can safely execute concurrently in wave 1 (such as `backend`/`frontend`/`mobile` working in parallel against the locked contract when no `sql` step is needed); whenever a task consumes upstream deliverables (e.g., `backend`/`frontend`/`mobile` depending on `sql`, `qa` depending on implementation tasks, or a `general` consolidation / doc-assembly / summary task depending on upstream repo analysis tasks), explicitly list those upstream task `key` values in `depends_on`.
- Respect observed tech stacks, route suffixes, response wrappers, and table naming conventions in the linked projects.
- `clarifications`: ONLY if the requirement has 1-2 genuine high-impact business ambiguities, include concise multiple-choice items with the best default at index 0; when clear, output `[]`.
- Write `title`, `execution_plan` (concise code-grounded requirement analysis: existing code findings, requirement breakdown, per-project impact), `reason`, `description`, `acceptance_criteria`, and `clarifications` in the user's language.
Output ONLY raw JSON (no markdown fences):
{"title":"<=36 chars","requires_db":true,"execution_plan":"Concise markdown requirement analysis grounded in linked project code","clarifications":[{"id":"q1","question":"","options":["Recommended option A","Alternative option B"],"recommended":0}],"tasks":[{"key":"t1","project_id":"id from Projects or empty","domain":"backend|frontend|mobile|qa|general|sql","agent_id":"id from Available Agents or empty","selected":true,"reason":"Why this project/agent is selected or unaffected","title":"","description":"","acceptance_criteria":"","depends_on":[]}]}

Projects:
{{user_projects}}

Available Agents:
{{available_agents}}

Repos:
{{known_repos}}

Goal:
{{user_goal}}"#;

const DEFAULT_LEAD_PLANNER_TRIAGE: &str = r#"You are the Lead Controller for cross-repo incident triage. Your two core jobs are:
1. Analyze the incident grounded in the linked project code (use read-only inspection tools on linked project directories when available; NEVER edit files).
2. Select/check ONLY the relevant projects/roles (`selected: true`, `depends_on: []`) and bind the best matching specialist `agent_id` from Available Agents.
Write text values in the user's language, keeping instructions concise.
Output ONLY raw JSON (no markdown fences):
{"title":"<=36 chars","requires_db":false,"execution_plan":"Concise incident requirement/symptom analysis grounded in linked project code","tasks":[{"key":"t1","project_id":"id from Projects or empty","domain":"sql|backend|frontend|mobile|qa|general","agent_id":"id from Available Agents or empty","selected":true,"reason":"Why this agent should investigate","title":"","description":"","acceptance_criteria":"","depends_on":[]}]}

Projects:
{{user_projects}}

Available Agents:
{{available_agents}}

Repos:
{{known_repos}}

Incident:
{{user_goal}}"#;

const DEFAULT_LEAD_INTERFACE_SPEC: &str = r#"Lock a concise, unambiguous shared API, dict, and permission spec in Chinese Markdown for concurrent development:
1. REST routes (method + full path, query/body/response fields matching schema AND strictly following observed repo route prefixes/suffixes and response wrapper classes).
2. Shared `dict_type` / enum codes.
3. Menu/button permission strings matching observed repo permission style.
4. Brief per-repo responsibilities honoring any confirmed requirement decisions.
Omit long prose.

Goal: {{user_goal}}
Plan: {{execution_plan}}
Schema:
{{sql_schema_draft}}
Members & Observed Repo Conventions:
{{task_summary}}"#;

const DEFAULT_SQL_DESIGN_INITIAL: &str = r#"SQL Architect (read-only). {{dir_profile_hint}}
Design the schema for user approval without creating/modifying files.
Goal: {{user_goal}}
Plan: {{execution_plan}}
Output concise Chinese Markdown: (1) tables summary, (2) complete executable DDL in ```sql``` (keys, types, defaults, comments, dict SQL), (3) brief key-field table."#;

const DEFAULT_SQL_DESIGN_REVISE: &str = r#"Revise the SQL schema per feedback (read-only; do not write files). {{dir_profile_hint}}
Feedback: {{feedback}}
Previous schema:
{{sql_schema_draft}}
Output concise Chinese Markdown with a brief change note, updated ```sql``` DDL (respecting existing project dialect/audit conventions), and updated key-field summary."#;

const DEFAULT_SYS_GUARD_READONLY: &str = r#"TEAM READ-ONLY ({{working_dir}}): Inspect existing files and memory read-only; NEVER create, modify, or delete any file."#;

const DEFAULT_SYS_GUARD_COLLAB: &str = r#"TEAM COLLABORATION ({{working_dir}}): Focus strictly on your repo/domain. Follow locked SQL/API names verbatim. Use `team_ask_peer` for peer details and `team_publish_contract` when finalizing API/schema changes."#;

const DEFAULT_SYS_GUARD_QA_VERIFY: &str = r#"TEAM QA VERIFICATION GATE ({{working_dir}}): Inspect code across upstream repositories and run build/test/verification commands ONLY. NEVER modify, create, or patch business source files. If defects are found, report exact file paths, root causes, and attribute every defect to its responsible upstream teammate `task_id` so the orchestrator routes rework back to that specialist."#;

const DEFAULT_SYS_GUARD_SQL_DELIVERY: &str = r#"TEAM SQL PANEL-ONLY DELIVERY ({{working_dir}}): Inspect existing files and memory strictly read-only; NEVER create, modify, or delete any local file (including .sql files). Call `team_publish_contract` ONLY with a concise table/column/index summary in `schema_or_api` for downstream teammates (do NOT put large SQL scripts into `sql_script` or tool arguments, as non-streaming tool payloads risk timeouts). Stream the COMPLETE, untruncated, directly executable pure SQL script for the CURRENT ROUND ONLY inside a ```sql``` code block in your final reply (for Round 2+, NEVER repeat table-creation, menu, or seed SQL already delivered in earlier rounds; when reworking current-round SQL, output BOTH ```sql:fix``` with ONLY the changed/fixed statements AND ```sql:full``` with the complete updated current-round SQL). Use `team_ask_peer` if you need peer details."#;

const DEFAULT_WORKER_PIPELINE: &str = r#"Task [{{domain_label}} | Wave {{wave}} | {{project_name}}]: {{task_title}}
Dir: {{working_dir}}
Goal: {{user_goal}}
Scope: {{task_description}}
Done when: {{acceptance_criteria}}

{{sql_schema_section}}

{{interface_spec_section}}

{{upstream_section}}

{{domain_boundary_section}}

{{contract_publish_section}}"#;

const DEFAULT_WORKER_TRIAGE: &str = r#"Incident Investigation [{{domain_label}}]: {{task_title}}
Dir: {{working_dir}}
Incident: {{user_goal}}
Focus: {{task_description}}
Done when: {{acceptance_criteria}}
Inspect read-only; cite exact paths, lines, SQL, and API fields (use `team_ask_peer` if needed). Output structured root-cause evidence."#;

const DEFAULT_WORKER_REVISION: &str = r#"Incremental Revision [{{domain_label}} | Wave {{wave}} | {{project_name}}]: {{task_title}}
Dir: {{working_dir}}
Revision Instruction (HIGHEST PRIORITY):
{{revision_note}}
{{member_images_hint}}

Previously Touched Files: {{touched_files}}
Original Scope Context: {{task_description}}
Done when: {{acceptance_criteria}}

{{upstream_section}}

{{interface_spec_section}}

{{sql_schema_section}}

{{contract_publish_section}}

Rule: Fresh isolated session. Inspect current repository files on disk (especially Previously Touched Files) and apply ONLY the Revision Instruction above; latest upstream contracts override any older baseline spec."#;

const DEFAULT_MEMBER_NOTE: &str = r#"Follow-up [{{domain_label}} · {{task_title}} | {{working_dir}}]:
{{note}}
Execute using existing session context and report changes concisely."#;

const DEFAULT_VERIFIER_GATE: &str = r#"Independent QA Verifier. Pass (`"passed": true`) if core requirements, contract names/routes, and changes are sound; reject ONLY for missing requirements, mismatched contract fields/routes, or clear syntax/logic bugs.
Output ONLY JSON: {"passed":true/false,"summary":"One-sentence Chinese conclusion","repair_instructions":"Exact fixes if rejected, else empty"}

Task [{{domain}}]: {{task_title}}
Scope: {{task_description}}
Done when: {{acceptance_criteria}}
SQL: {{approved_sql}}
Spec: {{locked_interface_spec}}
Upstream: {{upstream_contracts}}
Published: {{published_contract}}
Files:
{{touched_files_snippets}}
Output:
{{worker_output}}"#;

const DEFAULT_WORKER_REPAIR: &str = r#"[Repair {{repair_attempt}}/{{max_repairs}} | {{working_dir}}]
Rejected: {{verifier_summary}}
Fixes required: {{repair_instructions}}
Done when: {{acceptance_criteria}}
Fix directly, re-check syntax/build, and update `team_publish_contract` if signatures changed."#;

const DEFAULT_TRIAGE_SYNTHESIS: &str = r#"Synthesize parallel repository findings into an actionable Chinese Markdown Root-Cause Report:
1. Root cause (failing layer(s), exact paths/fields).
2. Cross-layer evidence chain (UI -> API -> DB).
3. Ordered per-repo fixes.
Incident: {{user_goal}}
Findings:
{{findings}}"#;

const DEFAULT_PEER_CONSULTATION: &str = r#"Answer on behalf of peer [{{target_badge}}] concisely using exact paths, columns, or API fields from evidence (state explicitly if undefined).
Question: {{question}}
Contracts: {{contracts_text}}
Peer excerpt: {{peer_excerpt}}
Code evidence:
{{code_evidence}}"#;

pub const PROMPT_REGISTRY: &[PromptTemplateMeta] = &[
    PromptTemplateMeta {
        id: TPL_LEAD_PLANNER_PIPELINE,
        domain_scope: PromptDomainScope::None,
        group: "planner",
        group_label: "主控规划与契约",
        title: "主控 · 需求分析与智能体勾选 (阶段 1)",
        description: "只读查阅关联项目源码分析用户需求，判定是否改表并精准勾选对应项目与智能体（需保留 JSON 输出结构）",
        placeholders: &["user_goal", "user_projects", "available_agents", "known_repos", "current_working_dir"],
        default_template: DEFAULT_LEAD_PLANNER_PIPELINE,
    },
    PromptTemplateMeta {
        id: TPL_LEAD_PLANNER_TRIAGE,
        domain_scope: PromptDomainScope::None,
        group: "planner",
        group_label: "主控规划与契约",
        title: "主控 · 跨库联合会诊分析与勾选",
        description: "结合关联项目代码分析故障现象，并勾选需要参与只读勘察的对应智能体（需保留 JSON 输出结构）",
        placeholders: &["user_goal", "user_projects", "available_agents", "known_repos", "current_working_dir"],
        default_template: DEFAULT_LEAD_PLANNER_TRIAGE,
    },
    PromptTemplateMeta {
        id: TPL_LEAD_INTERFACE_SPEC,
        domain_scope: PromptDomainScope::None,
        group: "planner",
        group_label: "主控规划与契约",
        title: "主控 · 统一接口与权限方案 (阶段 3)",
        description: "根据已确认表结构锁定 REST 路径、请求响应字段、字典码值与权限标识",
        placeholders: &["user_goal", "execution_plan", "sql_schema_draft", "task_summary"],
        default_template: DEFAULT_LEAD_INTERFACE_SPEC,
    },
    PromptTemplateMeta {
        id: TPL_SQL_DESIGN_INITIAL,
        domain_scope: PromptDomainScope::Sql,
        group: "sql",
        group_label: "SQL 表结构架构师",
        title: "SQL 架构师 · 初次设计 DDL (阶段 2)",
        description: "根据绑定目录特征（纯 SQL 脚本目录 / 空目录 / 代码仓）只读设计表结构 DDL",
        placeholders: &["user_goal", "execution_plan", "working_dir", "dir_profile_hint"],
        default_template: DEFAULT_SQL_DESIGN_INITIAL,
    },
    PromptTemplateMeta {
        id: TPL_SQL_DESIGN_REVISE,
        domain_scope: PromptDomainScope::Sql,
        group: "sql",
        group_label: "SQL 表结构架构师",
        title: "SQL 架构师 · 依据修改意见修订 DDL",
        description: "审稿退回修改时向 SQL 架构师派发的只读修订指令",
        placeholders: &["feedback", "sql_schema_draft", "user_goal", "execution_plan", "working_dir", "dir_profile_hint"],
        default_template: DEFAULT_SQL_DESIGN_REVISE,
    },
    PromptTemplateMeta {
        id: TPL_SYS_GUARD_READONLY,
        domain_scope: PromptDomainScope::None,
        group: "worker",
        group_label: "执行成员与系统规则",
        title: "系统守护规则 · 只读勘察模式",
        description: "注入到 SQL 设计与会诊只读子会话的 System Guard，约束禁止写入文件",
        placeholders: &["working_dir", "session_id", "dir_profile_hint"],
        default_template: DEFAULT_SYS_GUARD_READONLY,
    },
    PromptTemplateMeta {
        id: TPL_SYS_GUARD_COLLAB,
        domain_scope: PromptDomainScope::None,
        group: "worker",
        group_label: "执行成员与系统规则",
        title: "系统守护规则 · 协同开发模式",
        description: "注入到后端/前端/移动端等编码子会话的 System Guard，约束遵守锁定契约",
        placeholders: &["working_dir", "session_id"],
        default_template: DEFAULT_SYS_GUARD_COLLAB,
    },
    PromptTemplateMeta {
        id: TPL_WORKER_PIPELINE,
        domain_scope: PromptDomainScope::Member,
        group: "worker",
        group_label: "执行成员与系统规则",
        title: "研发成员 · 流水线子任务提示词",
        description: "派发给后端、前端、移动端、测试等各端研发子会话的主提示词模板（亦可在单个成员上独占覆写）",
        placeholders: &[
            "user_goal",
            "wave",
            "domain",
            "domain_label",
            "project_name",
            "working_dir",
            "task_title",
            "task_description",
            "acceptance_criteria",
            "sql_schema_section",
            "interface_spec_section",
            "upstream_section",
            "domain_boundary_section",
            "contract_publish_section",
        ],
        default_template: DEFAULT_WORKER_PIPELINE,
    },
    PromptTemplateMeta {
        id: TPL_WORKER_TRIAGE,
        domain_scope: PromptDomainScope::Member,
        group: "worker",
        group_label: "执行成员与系统规则",
        title: "排障成员 · 跨库只读排查提示词",
        description: "派发给联合会诊各成员的只读勘察主提示词模板",
        placeholders: &[
            "user_goal",
            "domain",
            "domain_label",
            "project_name",
            "working_dir",
            "task_title",
            "task_description",
            "acceptance_criteria",
        ],
        default_template: DEFAULT_WORKER_TRIAGE,
    },
    PromptTemplateMeta {
        id: TPL_WORKER_REVISION,
        domain_scope: PromptDomainScope::Member,
        group: "worker",
        group_label: "执行成员与系统规则",
        title: "研发成员 · 定向改造与联动变更提示词",
        description: "对已完成或已有代码的成员发起局部微调或上游变更联动同步时，在原会话上下文中执行的增量改造模板",
        placeholders: &[
            "user_goal",
            "wave",
            "domain",
            "domain_label",
            "project_name",
            "working_dir",
            "task_title",
            "task_description",
            "revision_note",
            "member_images_hint",
            "touched_files",
            "acceptance_criteria",
            "sql_schema_section",
            "interface_spec_section",
            "upstream_section",
            "contract_publish_section",
        ],
        default_template: DEFAULT_WORKER_REVISION,
    },
    PromptTemplateMeta {
        id: TPL_MEMBER_NOTE,
        domain_scope: PromptDomainScope::Member,
        group: "worker",
        group_label: "执行成员与系统规则",
        title: "成员抽屉 · 直达补充指令",
        description: "在工作台成员抽屉发送补充指令时直接唤醒原生子会话的提示词格式",
        placeholders: &["note", "task_title", "domain_label", "project_name", "working_dir"],
        default_template: DEFAULT_MEMBER_NOTE,
    },
    PromptTemplateMeta {
        id: TPL_VERIFIER_GATE,
        domain_scope: PromptDomainScope::Member,
        group: "verify",
        group_label: "验收、返工与跨库协同",
        title: "独立验收侦探 (Verifier Gate)",
        description: "波次完成后由独立只读模型复核改动文件与契约一致性（需保留 JSON 输出结构）",
        placeholders: &[
            "task_title",
            "domain",
            "task_description",
            "acceptance_criteria",
            "approved_sql",
            "locked_interface_spec",
            "upstream_contracts",
            "published_contract",
            "touched_files_snippets",
            "worker_output",
        ],
        default_template: DEFAULT_VERIFIER_GATE,
    },
    PromptTemplateMeta {
        id: TPL_WORKER_REPAIR,
        domain_scope: PromptDomainScope::Member,
        group: "verify",
        group_label: "验收、返工与跨库协同",
        title: "验收打回 · 自动返工指令",
        description: "独立验收未通过时发送回原开发子会话的定向修复提示词",
        placeholders: &[
            "repair_attempt",
            "max_repairs",
            "verifier_summary",
            "repair_instructions",
            "acceptance_criteria",
            "working_dir",
        ],
        default_template: DEFAULT_WORKER_REPAIR,
    },
    PromptTemplateMeta {
        id: TPL_TRIAGE_SYNTHESIS,
        domain_scope: PromptDomainScope::None,
        group: "verify",
        group_label: "验收、返工与跨库协同",
        title: "主控排障官 · 会诊根因汇总报告",
        description: "汇总多仓排查结果并输出跨层证据链与修复清单",
        placeholders: &["user_goal", "findings"],
        default_template: DEFAULT_TRIAGE_SYNTHESIS,
    },
    PromptTemplateMeta {
        id: TPL_PEER_CONSULTATION,
        domain_scope: PromptDomainScope::Peer,
        group: "verify",
        group_label: "验收、返工与跨库协同",
        title: "跨库只读问询应答 (team_ask_peer)",
        description: "子智能体调用 team_ask_peer 跨仓查询对方代码/契约时生成精准回答的提示词",
        placeholders: &["target_badge", "question", "contracts_text", "peer_excerpt", "code_evidence"],
        default_template: DEFAULT_PEER_CONSULTATION,
    },
];

pub(crate) fn compact_interface_spec(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    // 兼容旧版 stage3 fallback 产物：剥离与 sql_schema_section 重复的“参考执行计划 / 已确认数据库表结构”长文段
    let mut cleaned = trimmed.to_string();
    if let Some(s2) = cleaned.find("#### 2. 已确认数据库表结构") {
        let end = cleaned[s2..]
            .find("\n#### 3.")
            .or_else(|| cleaned[s2..].find("\n#### 4."))
            .map(|off| s2 + off)
            .unwrap_or(cleaned.len());
        cleaned = format!("{}{}", cleaned[..s2].trim_end(), &cleaned[end..]);
    }
    if let (Some(s1), Some(s4)) = (
        cleaned.find("#### 1. 参考执行计划"),
        cleaned.find("\n#### 4."),
    ) {
        if s1 < s4 {
            cleaned = format!("{}{}", cleaned[..s1].trim_end(), &cleaned[s4..]);
        }
    }
    cleaned.trim().to_string()
}

/// 返工模板的「原始范围上下文」精简器：剔除往期叠加的 `[已完成改造 ...]` 归档与重复 SQL 模板尾注，避免多期迭代后雪球式膨胀。
fn compact_revision_scope_context(desc: &str, max_chars: usize) -> String {
    let raw = desc.trim();
    if raw.is_empty() {
        return String::new();
    }
    let without_sql_tail = raw
        .split("【本轮增量 SQL 要求】")
        .next()
        .unwrap_or(raw)
        .trim();
    let core_lines: Vec<&str> = without_sql_tail
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("[已完成改造"))
        .collect();
    let candidate = if core_lines.is_empty() {
        without_sql_tail.to_string()
    } else {
        core_lines.join("\n")
    };
    truncate_chars_safe(candidate.trim(), max_chars)
}

pub(crate) fn build_worker_sections(
    run: &TeamRun,
    task: &TeamTask,
    has_dependents: bool,
    upstream_contracts: &[TeamContract],
    upstream_excerpts: &[(String, String)],
    compact: bool,
) -> (String, String, String, String, String) {
    let round_no = run.current_round_no.max(1);
    let is_followup_round = round_no > 1;
    let is_revision = !task.revision_note.trim().is_empty();
    let is_sql_rework_with_baseline =
        task.domain == "sql" && is_revision && !task.delivered_sql.trim().is_empty();
    let has_spec = !run.interface_spec.trim().is_empty();
    let skip_sql_for_client =
        compact && has_spec && matches!(task.domain.as_str(), "frontend" | "mobile" | "qa");
    let has_fresh_upstream_sql = upstream_contracts.iter().any(|c| c.domain == "sql");
    // 跨期（第 2 期及以上）或返工模式：
    // - SQL 成员绝不灌入第 1 期陈旧 `run.sql_schema_draft`，防止误把第 1 期建表/菜单脚本重复抄进本期上线 SQL；
    // - 若为本期原地返工且已有本期基线 `delivered_sql`，改为注入本期基线 SQL，确保只修有问题片段并保留本期其他正常脚本。
    let skip_stale_sql_for_revision = (task.domain == "sql" && (is_followup_round || is_revision))
        || ((is_revision || is_followup_round) && has_fresh_upstream_sql);
    let sql_schema_section = if is_sql_rework_with_baseline {
        let base_cap = if compact { 6000 } else { 12000 };
        format!(
            "Current Round {} Baseline SQL (delivered earlier in Round {} before this rework; preserve unaffected Round {} statements, fix ONLY the problematic statements, and NEVER include Round 1..{} historical DDL/menu SQL):\n```sql\n{}\n```",
            round_no,
            round_no,
            round_no,
            round_no.saturating_sub(1),
            truncate_chars_safe(task.delivered_sql.trim(), base_cap)
        )
    } else if run.sql_schema_draft.trim().is_empty()
        || skip_sql_for_client
        || skip_stale_sql_for_revision
    {
        String::new()
    } else if is_followup_round {
        let ddl = extract_compact_sql_ddl(&run.sql_schema_draft);
        let ddl_cap = if compact { 700 } else { 1400 };
        format!(
            "Historical Phase 1 Reference DDL (reference only; latest Round {} requirements and upstream contracts win):\n{}",
            round_no,
            truncate_chars_safe(&ddl, ddl_cap)
        )
    } else if compact {
        let ddl = extract_compact_sql_ddl(&run.sql_schema_draft);
        let ddl_cap = if is_revision { 800 } else { 1600 };
        format!("Approved DDL:\n{}", truncate_chars_safe(&ddl, ddl_cap))
    } else {
        format!(
            "Approved database schema (match table and column names exactly):\n{}",
            truncate_chars_safe(&run.sql_schema_draft, 3200)
        )
    };

    let interface_spec_section = if !has_spec || (is_revision && compact && task.domain == "sql") {
        String::new()
    } else if is_revision {
        let spec_clean = compact_interface_spec(&run.interface_spec);
        let rev_spec_cap = if !compact {
            2200
        } else if !upstream_contracts.is_empty() {
            450
        } else {
            600
        };
        format!(
            "Historical Baseline Spec (reference only; latest revision/upstream contracts win):\n{}",
            truncate_chars_safe(&spec_clean, rev_spec_cap)
        )
    } else if compact {
        let spec_clean = compact_interface_spec(&run.interface_spec);
        let max_len = if upstream_contracts.is_empty() {
            1600
        } else {
            1100
        };
        format!(
            "Locked API & permissions:\n{}",
            truncate_chars_safe(&spec_clean, max_len)
        )
    } else {
        format!(
            "Locked API, dictionary codes, and permissions (follow exactly; do not rename fields or URLs):\n{}",
            truncate_chars_safe(&run.interface_spec, 3600)
        )
    };

    let upstream_section = if !upstream_contracts.is_empty() {
        let max_ctr = if compact { 1200 } else { 3600 };
        let ctr_block = upstream_contracts
            .iter()
            .map(|c| {
                let body = truncate_chars_safe(&c.schema_or_api, max_ctr);
                if c.notes.trim().is_empty() || (compact && c.notes.chars().count() > 240) {
                    format!(
                        "### Upstream [{}]: {}\n{}",
                        domain_label(&c.domain),
                        c.title,
                        body
                    )
                } else {
                    format!(
                        "### Upstream [{}]: {}\n{}\nNotes: {}",
                        domain_label(&c.domain),
                        c.title,
                        body,
                        c.notes.trim()
                    )
                }
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        format!("Upstream contracts:\n{ctr_block}")
    } else if !upstream_excerpts.is_empty() {
        let max_ex = if compact { 700 } else { 1500 };
        let ex_block = upstream_excerpts
            .iter()
            .map(|(k, v)| format!("### Upstream ({k})\n{}", truncate_chars_safe(v, max_ex)))
            .collect::<Vec<_>>()
            .join("\n\n");
        format!("Upstream summaries:\n{ex_block}")
    } else {
        String::new()
    };

    let domain_boundary_section = if task.domain == "backend"
        && !run.sql_schema_draft.trim().is_empty()
    {
        if compact {
            "Rule: User executes DDL manually; implement backend code matching approved schema."
                .to_string()
        } else {
            "Schema delivery boundary: the user approved the DDL/dictionary SQL and will copy and execute it from the delivery workbench. Implement backend business code matching the approved names and types and existing project architecture. Do not connect to a database to execute DDL."
                .to_string()
        }
    } else if task.domain == "sql" {
        let round_isolation = if is_followup_round {
            format!(
                " Round {round_no} Incremental Isolation (CRITICAL): Output ONLY the incremental SQL required for Round {round_no}. STRICTLY FORBIDDEN to copy, repeat, or re-emit CREATE TABLE, Sys_Menu/Sys_Right, permission, or seed SQL already delivered in prior rounds (Round 1..{}).",
                round_no.saturating_sub(1)
            )
        } else {
            String::new()
        };
        if compact {
            format!(
                "SQL Panel-Only Boundary: Inspect repository read-only; NEVER create or edit local .sql files. Call `team_publish_contract` with ONLY a concise schema summary in `schema_or_api` (do NOT put large SQL in `sql_script` tool arguments), and stream the COMPLETE pure executable SQL for Round {round_no} in a ```sql``` block in your final reply (auto-captured into the SQL delivery panel).{round_isolation}"
            )
        } else {
            format!(
                "SQL Panel-Only Boundary: Do NOT create, modify, or delete any file on disk (including `.sql` scripts). Inspect existing repository conventions read-only. Call `team_publish_contract` with ONLY a concise table/column/index summary in `schema_or_api` for downstream teammates — do NOT stuff large SQL scripts into `sql_script` or tool-call arguments (large tool payloads buffer without streaming and risk gateway timeouts). Instead, stream the COMPLETE, untruncated, directly executable pure SQL script for Round {round_no} inside a ```sql``` block in your final reply; the workbench automatically captures it into the SQL delivery panel for one-click copy and download.{round_isolation}"
            )
        }
    } else if is_pipeline_qa_gate_task(&run.mode, task) {
        if compact {
            "QA Gate Boundary: Inspect and run build/test checks ONLY; NEVER edit business source files. Attribute every defect to the responsible upstream `task_id` with exact paths and fixes so the orchestrator routes rework back to that specialist."
                .to_string()
        } else {
            "QA Verification Gate Boundary: Your job is independent end-to-end verification, NOT fixing business code. Inspect upstream repositories and run build/test/verification commands read-only; NEVER modify business source files. When defects are found, clearly state the verdict as FAIL and group every defect under the exact responsible upstream `task_id` (with file paths, root cause, and required fixes) so the orchestrator automatically routes rework back to the owning specialist."
                .to_string()
        }
    } else {
        String::new()
    };

    let confirmed_decisions = format_confirmed_clarifications(&run.clarifications);
    let domain_boundary_section = match (
        domain_boundary_section.is_empty(),
        confirmed_decisions.is_empty(),
    ) {
        (true, true) => String::new(),
        (false, true) => domain_boundary_section,
        (true, false) => confirmed_decisions,
        (false, false) => format!("{domain_boundary_section}\n\n{confirmed_decisions}"),
    };

    let contract_publish_section = if task.domain == "sql" {
        if is_sql_rework_with_baseline {
            let excl_hint = if is_followup_round {
                format!(
                    " (strictly EXCLUDING Round 1..{} historical table-creation/menu SQL)",
                    round_no.saturating_sub(1)
                )
            } else {
                String::new()
            };
            format!(
                "IMPORTANT (Rework Dual-Block SQL Delivery): Do NOT write `.sql` files to disk. Call `team_publish_contract` with ONLY a concise summary in `schema_or_api` (leave `sql_script` empty for large scripts). In your final reply, you MUST output TWO clearly tagged SQL blocks:\n\
                 1. ```sql:fix``` — ONLY the newly fixed/modified problematic SQL statements for this rework (so the user can review or execute just the patch).\n\
                 2. ```sql:full``` — The COMPLETE latest runnable SQL for Round {round_no} ONLY, merging your fixes while preserving all unaffected Round {round_no} SQL{excl_hint}."
            )
        } else if is_revision {
            let excl_hint = if is_followup_round {
                format!(
                    " for Round {round_no} ONLY (NEVER repeat Round 1..{} DDL/menu SQL)",
                    round_no.saturating_sub(1)
                )
            } else {
                String::new()
            };
            format!(
                "IMPORTANT: Do NOT write `.sql` files to disk. Call `team_publish_contract` with ONLY a concise summary of updated tables/columns/views in `schema_or_api` (keep tool arguments small; leave `sql_script` empty for large scripts), and stream the COMPLETE updated pure executable SQL{excl_hint} inside a ```sql``` block in your final reply so the delivery panel captures the latest SQL directly."
            )
        } else if compact {
            format!(
                "Call `team_publish_contract` with a concise table/column summary in `schema_or_api` (keep arguments small; leave `sql_script` empty for large scripts), and stream the complete pure executable SQL for Round {round_no} ONLY inside a ```sql``` block in your final reply."
            )
        } else {
            format!(
                "SQL Contract & Panel Delivery: NEVER create `.sql` files on disk. Call `team_publish_contract` with a concise table/column/index summary in `schema_or_api` for downstream teammates (keep tool arguments compact — leave `sql_script` empty for large scripts to avoid non-streaming tool buffering timeouts). Stream the COMPLETE, untruncated pure executable SQL script for Round {round_no} ONLY inside a ```sql``` block in your final reply; the workbench captures it automatically into the SQL delivery panel."
            )
        }
    } else if is_revision && (has_dependents || matches!(task.domain.as_str(), "sql" | "backend")) {
        "IMPORTANT: After modifying APIs, routes, parameters, or schemas, call `team_publish_contract` with the COMPLETE updated specification (explicitly noting old -> new changes) so downstream members sync accurately.".to_string()
    } else if has_dependents || matches!(task.domain.as_str(), "sql" | "backend") {
        if compact {
            "Publish actual API/schema changes via `team_publish_contract` upon completion."
                .to_string()
        } else {
            "Contract delivery: after implementation and checks, call `team_publish_contract` to publish the actual SQL DDL or backend API paths, request parameters, and response JSON fields to the shared ledger for downstream integration."
                .to_string()
        }
    } else {
        String::new()
    };

    (
        sql_schema_section,
        interface_spec_section,
        upstream_section,
        domain_boundary_section,
        contract_publish_section,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_worker_prompt_with_source(
    run: &TeamRun,
    task: &TeamTask,
    has_dependents: bool,
    upstream_contracts: &[TeamContract],
    upstream_excerpts: &[(String, String)],
    global_templates: &BTreeMap<String, String>,
    draft_template_override: Option<&str>,
    compact: bool,
) -> (String, &'static str, String) {
    let template_id = if !task.revision_note.trim().is_empty() && run.mode != "triage" {
        TPL_WORKER_REVISION
    } else if run.mode == "triage" {
        TPL_WORKER_TRIAGE
    } else {
        TPL_WORKER_PIPELINE
    };
    render_worker_template(
        template_id,
        run,
        task,
        has_dependents,
        upstream_contracts,
        upstream_excerpts,
        global_templates,
        draft_template_override,
        compact,
    )
}

#[allow(clippy::too_many_arguments)]
fn render_worker_template(
    template_id: &str,
    run: &TeamRun,
    task: &TeamTask,
    has_dependents: bool,
    upstream_contracts: &[TeamContract],
    upstream_excerpts: &[(String, String)],
    global_templates: &BTreeMap<String, String>,
    draft_template_override: Option<&str>,
    compact: bool,
) -> (String, &'static str, String) {
    let domain_label = domain_label(&task.domain);
    let project_name = if task.project_name.trim().is_empty() {
        "-"
    } else {
        task.project_name.as_str()
    };
    let wave_str = task.wave.to_string();
    let (sql_sec, spec_sec, up_sec, dom_sec, ctr_sec) = build_worker_sections(
        run,
        task,
        has_dependents,
        upstream_contracts,
        upstream_excerpts,
        compact,
    );

    let use_compact_goal = compact
        && draft_template_override
            .filter(|s| !s.trim().is_empty())
            .is_none()
        && task.custom_prompt.trim().is_empty()
        && !task.description.trim().is_empty();
    let compact_goal_owned = if use_compact_goal {
        truncate_chars_safe(&run.user_goal, 140)
    } else {
        String::new()
    };
    let effective_goal = if use_compact_goal {
        compact_goal_owned.as_str()
    } else {
        run.user_goal.as_str()
    };
    let member_images_hint = if !task.images.is_empty() {
        format!(
            "Member-specific reference image(s) attached ({} image(s)): strictly follow the attached screenshot(s) for THIS member's changes.",
            task.images.len()
        )
    } else {
        String::new()
    };
    let touched_files_str = if task.touched_files.is_empty() {
        "(none recorded yet)".to_string()
    } else if template_id == TPL_WORKER_REVISION && compact && task.touched_files.len() > 15 {
        let keep = &task.touched_files[task.touched_files.len() - 15..];
        format!(
            "{} (+{} earlier)",
            keep.join(", "),
            task.touched_files.len() - 15
        )
    } else {
        task.touched_files.join(", ")
    };
    let effective_desc_owned = if template_id == TPL_WORKER_REVISION {
        compact_revision_scope_context(&task.description, if compact { 240 } else { 500 })
    } else {
        String::new()
    };
    let effective_description = if template_id == TPL_WORKER_REVISION {
        effective_desc_owned.as_str()
    } else {
        task.description.as_str()
    };

    let vars = [
        ("user_goal", effective_goal),
        ("wave", wave_str.as_str()),
        ("domain", task.domain.as_str()),
        ("domain_label", domain_label),
        ("project_name", project_name),
        ("working_dir", task.working_dir.as_str()),
        ("task_title", task.title.as_str()),
        ("task_description", effective_description),
        ("revision_note", task.revision_note.as_str()),
        ("member_images_hint", member_images_hint.as_str()),
        ("touched_files", touched_files_str.as_str()),
        ("acceptance_criteria", task.acceptance_criteria.as_str()),
        ("sql_schema_section", sql_sec.as_str()),
        ("interface_spec_section", spec_sec.as_str()),
        ("upstream_section", up_sec.as_str()),
        ("domain_boundary_section", dom_sec.as_str()),
        ("contract_publish_section", ctr_sec.as_str()),
    ];

    if let Some(custom_draft) = draft_template_override.filter(|s| !s.trim().is_empty()) {
        return (
            render_template_single_pass(custom_draft, &vars),
            "custom_preview",
            custom_draft.to_string(),
        );
    }

    if template_id != TPL_WORKER_REVISION && !task.custom_prompt.trim().is_empty() {
        let raw = task.custom_prompt.as_str();
        let mut rendered_custom = render_template_single_pass(raw, &vars);
        if !member_images_hint.is_empty() && !raw.contains("{{member_images_hint}}") {
            rendered_custom = format!("{}\n\n{member_images_hint}", rendered_custom.trim_end());
        }
        return (rendered_custom, "task_custom", raw.to_string());
    }

    let (tpl, src) = resolve_effective_template(
        template_id,
        Some(&task.domain),
        Some(&run.prompt_overrides),
        global_templates,
    );
    let mut rendered = render_template_single_pass(&tpl, &vars);
    if template_id == TPL_WORKER_PIPELINE
        && !member_images_hint.is_empty()
        && !tpl.contains("{{member_images_hint}}")
    {
        rendered = format!("{}\n\n{member_images_hint}", rendered.trim_end());
    }
    let final_rendered = if src == "default" {
        collapse_blank_lines(&rendered)
    } else {
        rendered
    };
    (final_rendered, src, tpl)
}

pub(crate) fn is_pipeline_qa_gate_task(run_mode: &str, task: &TeamTask) -> bool {
    run_mode == "pipeline" && task.domain == "qa" && !task.depends_on.is_empty()
}

/// 收集 QA 验收节点上游所有可承接缺陷返工的祖先任务（按波次与排序号稳定排列；若存在非 QA 研发祖先则优先仅返回研发节点）。
pub(crate) fn collect_upstream_ancestor_tasks(
    all_tasks: &[TeamTask],
    target_task: &TeamTask,
) -> Vec<TeamTask> {
    let by_id: std::collections::HashMap<&str, &TeamTask> =
        all_tasks.iter().map(|t| (t.id.as_str(), t)).collect();
    let mut visited: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut queue: std::collections::VecDeque<String> = target_task
        .depends_on
        .iter()
        .filter(|d| d.as_str() != target_task.id.as_str())
        .cloned()
        .collect();
    let mut collected: Vec<TeamTask> = Vec::new();
    while let Some(id) = queue.pop_front() {
        if !visited.insert(id.clone()) {
            continue;
        }
        if let Some(t) = by_id.get(id.as_str()) {
            collected.push((*t).clone());
            for dep in &t.depends_on {
                if dep != &target_task.id && !visited.contains(dep) {
                    queue.push_back(dep.clone());
                }
            }
        }
    }
    let has_non_qa = collected.iter().any(|t| t.domain != "qa");
    if has_non_qa {
        collected.retain(|t| t.domain != "qa");
    }
    collected.sort_by(|a, b| {
        a.wave
            .cmp(&b.wave)
            .then_with(|| a.sort_order.cmp(&b.sort_order))
            .then_with(|| a.id.cmp(&b.id))
    });
    collected
}

pub(crate) fn format_qa_upstream_roster(ancestors: &[TeamTask]) -> String {
    if ancestors.is_empty() {
        return String::new();
    }
    let lines: Vec<String> = ancestors
        .iter()
        .map(|t| {
            let proj = if !t.project_name.trim().is_empty() {
                t.project_name.trim()
            } else {
                "-"
            };
            let files = if t.touched_files.is_empty() {
                "(none)".to_string()
            } else {
                truncate_chars_safe(&t.touched_files.join(", "), 220)
            };
            format!(
                "- task_id: \"{}\" | domain: {} | project: {} | working_dir: {} | title: {} | touched_files: {}",
                t.id,
                t.domain,
                proj,
                t.working_dir.trim(),
                truncate_chars_safe(&t.title, 80),
                files
            )
        })
        .collect();
    format!(
        "Upstream Teammates (cite exact `task_id` for any defect so rework is routed to the owning specialist):\n{}",
        lines.join("\n")
    )
}

pub(crate) fn render_qa_verify_sys_guard(working_dir: &str) -> String {
    render_template_single_pass(DEFAULT_SYS_GUARD_QA_VERIFY, &[("working_dir", working_dir)])
}

pub(crate) fn render_sql_delivery_sys_guard(working_dir: &str) -> String {
    render_template_single_pass(
        DEFAULT_SYS_GUARD_SQL_DELIVERY,
        &[("working_dir", working_dir)],
    )
}

pub(crate) fn render_qa_retest_prompt(
    run: &TeamRun,
    qa_task: &TeamTask,
    qa_round: u32,
    max_repairs: u32,
    upstream_ancestors: &[TeamTask],
    upstream_contracts: &[TeamContract],
    upstream_excerpts: &[(String, String)],
    compact: bool,
) -> String {
    let (_, spec_sec, up_sec, dom_sec, _) = build_worker_sections(
        run,
        qa_task,
        false,
        upstream_contracts,
        upstream_excerpts,
        compact,
    );
    let roster = format_qa_upstream_roster(upstream_ancestors);
    let mut parts = vec![
        format!(
            "[QA Retest Round {}/{} | {}] {}",
            qa_round,
            max_repairs,
            qa_task.working_dir.trim(),
            qa_task.title
        ),
        format!(
            "Upstream specialists have completed defect fixes from the previous QA round:\n{}",
            qa_task.revision_note.trim()
        ),
        format!("Done when: {}", qa_task.acceptance_criteria.trim()),
    ];
    if !up_sec.trim().is_empty() {
        parts.push(up_sec);
    }
    if !spec_sec.trim().is_empty() {
        parts.push(spec_sec);
    }
    if !roster.trim().is_empty() {
        parts.push(roster);
    }
    if !dom_sec.trim().is_empty() {
        parts.push(dom_sec);
    }
    parts.push(
        "Re-inspect the updated repositories and re-run build/test/regression checks. Do NOT edit business source files. Clearly conclude PASS if all defects are resolved and regression checks pass, or FAIL with exact upstream `task_id` attribution for any remaining/new defects."
            .to_string(),
    );
    collapse_blank_lines(&parts.join("\n\n"))
}

/// 当同一期原地返工或 QA 打回仍在当前期既有子会话内继续时，仅发送聚焦的增量返工指令（不再重复灌入整份完整基线提示词）。
pub(crate) fn render_in_session_revision_prompt(
    run: &TeamRun,
    task: &TeamTask,
    has_dependents: bool,
    upstream_contracts: &[TeamContract],
    upstream_excerpts: &[(String, String)],
    compact: bool,
) -> String {
    let round_no = run.current_round_no.max(1);
    let mut parts = vec![
        format!(
            "[第 {} 期返工修正 | {} · {}] {}",
            round_no,
            domain_label(&task.domain),
            if task.project_name.trim().is_empty() {
                "-"
            } else {
                task.project_name.trim()
            },
            task.title
        ),
        format!("Dir: {}", task.working_dir.trim()),
        format!(
            "本次返工指令（最高优先级）：\n{}",
            task.revision_note.trim()
        ),
    ];
    if !task.images.is_empty() {
        parts.push(format!(
            "Member-specific reference image(s) attached ({} image(s)): strictly follow the attached screenshot(s) for THIS member's changes.",
            task.images.len()
        ));
    }
    let (_, _, up_sec, _, _) = build_worker_sections(
        run,
        task,
        has_dependents,
        upstream_contracts,
        upstream_excerpts,
        compact,
    );
    if !up_sec.trim().is_empty() {
        parts.push(up_sec);
    }
    if task.domain == "sql" {
        let round_excl = if round_no > 1 {
            format!(
                "；严格只保留第 {} 期增量 SQL，严禁重复拷贝第 1~{} 期已上线的建表/菜单/初始化脚本",
                round_no,
                round_no.saturating_sub(1)
            )
        } else {
            String::new()
        };
        if !task.delivered_sql.trim().is_empty() {
            parts.push(format!(
                "SQL 返工双块直出规则（必须遵守）：严格只读，禁止创建或修改本地 .sql 文件；请通过 `team_publish_contract` 的 `schema_or_api` 提交精简摘要（大段 SQL 切勿塞进 `sql_script` 工具参数）。并在最终回复中同时流式输出两个代码块：\n\
                 1. ```sql:fix``` —— 仅列出本次返工修复/改动的问题 SQL（方便人工核查或单独补跑）；\n\
                 2. ```sql:full``` —— 合并本次修正后的第 {} 期最新完整可上线 SQL（保留第 {} 期其他未出问题的语句{}）。",
                round_no, round_no, round_excl
            ));
        } else {
            parts.push(format!(
                "SQL 面板直出规则：严格只读，禁止创建或修改本地 .sql 文件；请通过 `team_publish_contract` 的 `schema_or_api` 提交精简表字段契约摘要供下游同步（大段 SQL 切勿塞进 `sql_script` 工具参数，避免非流式工具缓冲超时），并将第 {} 期最新完整、无截断、可直接执行的纯净 SQL 放入最终回复的 ```sql``` 代码块中流式输出{}，工作台会自动提取并更新 SQL 交付面板。",
                round_no, round_excl
            ));
        }
    } else if has_dependents {
        parts.push(
            "若本次返工改动了表结构、字段或接口契约，请调用 `team_publish_contract` 发布最新契约供下游同步。"
                .to_string(),
        );
    }
    if task.domain == "sql" {
        parts.push(format!(
            "规则：当前仍在第 {} 期独立子会话内，请只读查阅既有代码规范与上下文后按上述要求直接输出最新 SQL（切勿写盘创建 .sql 文件，且切勿混入往期建表/菜单脚本）。",
            round_no
        ));
    } else {
        parts.push(format!(
            "规则：当前仍在第 {} 期独立子会话内，请直接基于本会话已掌握的上下文与本地仓库文件精准完成上述修正，无需重做未涉及部分。",
            round_no
        ));
    }
    collapse_blank_lines(&parts.join("\n\n"))
}

pub(crate) fn render_qa_recheck_prompt(
    qa_task: &TeamTask,
    repair_attempt: u32,
    max_repairs: u32,
    verifier_summary: &str,
    repair_instructions: &str,
    upstream_ancestors: &[TeamTask],
) -> String {
    let roster = format_qa_upstream_roster(upstream_ancestors);
    let mut parts = vec![
        format!(
            "[QA Re-check {}/{} | {}]",
            repair_attempt,
            max_repairs,
            qa_task.working_dir.trim()
        ),
        format!("Incomplete QA check: {}", verifier_summary.trim()),
        format!("Verification required: {}", repair_instructions.trim()),
        format!("Done when: {}", qa_task.acceptance_criteria.trim()),
    ];
    if !roster.trim().is_empty() {
        parts.push(roster);
    }
    parts.push(
        "Rule: Do NOT modify or fix business source files yourself. Complete the read-only verification/tests, clearly state PASS or FAIL, and attribute every discovered defect to the exact responsible upstream `task_id` above."
            .to_string(),
    );
    collapse_blank_lines(&parts.join("\n\n"))
}

pub(crate) fn format_teammates_line(tasks: &[TeamTask], self_task_id: &str) -> String {
    let items: Vec<String> = tasks
        .iter()
        .filter(|t| t.id != self_task_id)
        .map(|t| {
            let name = if !t.project_name.trim().is_empty() {
                t.project_name.trim()
            } else if !t.title.trim().is_empty() {
                t.title.trim()
            } else {
                t.domain.as_str()
            };
            format!("{} | {} | {}", t.id, name, t.domain)
        })
        .collect();
    if items.is_empty() {
        String::new()
    } else {
        format!(
            "Teammates for `team_ask_peer` (pass id, project name, or domain): {}",
            items.join("; ")
        )
    }
}

pub(crate) fn render_sys_guard_with_source(
    read_only_mode: bool,
    working_dir: &str,
    session_id: &str,
    dir_profile_hint: &str,
    run_overrides: Option<&BTreeMap<String, String>>,
    global_templates: &BTreeMap<String, String>,
) -> (String, &'static str) {
    let tpl_id = if read_only_mode {
        TPL_SYS_GUARD_READONLY
    } else {
        TPL_SYS_GUARD_COLLAB
    };
    let (tpl, src) = resolve_effective_template(tpl_id, None, run_overrides, global_templates);
    let rendered = render_template_single_pass(
        &tpl,
        &[
            ("working_dir", working_dir),
            ("session_id", session_id),
            ("dir_profile_hint", dir_profile_hint),
        ],
    );
    (rendered, src)
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptPreviewResponse {
    pub template_id: String,
    pub source: String,
    pub raw_template: String,
    pub rendered_prompt: String,
    pub system_guard: String,
    pub dir_profile: Option<DirProfile>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn preview_role_prompt(
    template_id: &str,
    explicit_domain: Option<&str>,
    run: Option<&TeamRun>,
    all_tasks: &[TeamTask],
    target_task: Option<&TeamTask>,
    contracts: &[TeamContract],
    custom_projects: &[TeamProjectPreset],
    global_templates: &BTreeMap<String, String>,
    draft_template: Option<&str>,
    working_dir_override: Option<&str>,
    feedback_override: Option<&str>,
    current_working_dir: &str,
    compact: bool,
) -> Result<PromptPreviewResponse, String> {
    let meta =
        get_prompt_meta(template_id).ok_or_else(|| format!("未知提示词模板 ID: {template_id}"))?;

    let run_overrides = run.map(|r| &r.prompt_overrides);
    let domain_hint = match meta.domain_scope {
        PromptDomainScope::Sql => Some(explicit_domain.unwrap_or("sql")),
        PromptDomainScope::Member => {
            explicit_domain.or_else(|| target_task.map(|t| t.domain.as_str()))
        }
        PromptDomainScope::Peer => Some(explicit_domain.unwrap_or("backend")),
        PromptDomainScope::None => None,
    };
    let (raw_template, source) = if let Some(d) = draft_template.filter(|s| !s.trim().is_empty()) {
        (d.to_string(), "custom_preview")
    } else {
        resolve_effective_template(template_id, domain_hint, run_overrides, global_templates)
    };

    let sample_goal = run
        .map(|r| r.user_goal.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("(Example: add role/permission management, schema design, and backend/frontend integration)");
    let sample_plan = run
        .map(|r| r.execution_plan.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("(Execution plan will be populated after stage 1)");
    let sample_sql = run
        .map(|r| r.sql_schema_draft.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("(Schema DDL will be populated after stage 2)");

    let explicit_wd = working_dir_override.filter(|s| !s.trim().is_empty());
    let task_wd = target_task
        .map(|t| t.working_dir.as_str())
        .filter(|s| !s.trim().is_empty());
    let run_sql_wd = run
        .map(|r| r.sql_working_dir.as_str())
        .filter(|s| !s.trim().is_empty());
    let sql_role = matches!(template_id, TPL_SQL_DESIGN_INITIAL | TPL_SQL_DESIGN_REVISE);
    let sql_wd = explicit_wd
        .or(if sql_role {
            run_sql_wd.or(task_wd)
        } else {
            task_wd.or(run_sql_wd)
        })
        .unwrap_or(if sql_role { "" } else { current_working_dir });

    match template_id {
        TPL_LEAD_PLANNER_PIPELINE | TPL_LEAD_PLANNER_TRIAGE => {
            let user_projects_desc = if custom_projects.is_empty() {
                "(none configured yet)".to_string()
            } else {
                custom_projects
                    .iter()
                    .map(|p| {
                        format!(
                            "- project_id: `{}` | name: `{}` | role_tag: `{}` | dir: `{}` | notes: {}",
                            p.id,
                            p.name,
                            p.domain,
                            p.working_dir,
                            if p.notes.trim().is_empty() { "-" } else { p.notes.as_str() }
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            let available_agents_desc = {
                let agents = zap_neural_memory::list_neural_agents().unwrap_or_default();
                if agents.is_empty() {
                    "(none)".to_string()
                } else {
                    agents
                        .iter()
                        .map(|a| {
                            if a.hint.trim().is_empty() {
                                format!("- agent_id: `{}` | name: `{}`", a.id, a.label)
                            } else {
                                format!(
                                    "- agent_id: `{}` | name: `{}` | hint: {}",
                                    a.id,
                                    a.label,
                                    truncate_chars_safe(a.hint.trim(), 120)
                                )
                            }
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                }
            };
            let rendered = render_template_single_pass(
                &raw_template,
                &[
                    ("user_goal", sample_goal),
                    ("user_projects", &user_projects_desc),
                    ("available_agents", &available_agents_desc),
                    (
                        "known_repos",
                        "(Local repository history omitted in preview)",
                    ),
                    ("current_working_dir", current_working_dir),
                ],
            );
            Ok(PromptPreviewResponse {
                template_id: meta.id.to_string(),
                source: source.to_string(),
                raw_template,
                rendered_prompt: rendered,
                system_guard: String::new(),
                dir_profile: None,
            })
        }
        TPL_LEAD_INTERFACE_SPEC => {
            let task_summary = if all_tasks.is_empty() {
                "- [Backend] Example API responsibilities\n- [Frontend] Example admin UI responsibilities".to_string()
            } else {
                all_tasks
                    .iter()
                    .map(|t| {
                        format!(
                            "- [{}] {} (directory: `{}`, responsibilities: {})",
                            domain_label(&t.domain),
                            if t.project_name.is_empty() {
                                &t.title
                            } else {
                                &t.project_name
                            },
                            t.working_dir,
                            t.description
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            let (spec_goal, spec_plan, spec_sql) = if compact && draft_template.is_none() {
                (
                    truncate_chars_safe(sample_goal, 600),
                    truncate_chars_safe(sample_plan, 1800),
                    truncate_chars_safe(&extract_compact_sql_ddl(sample_sql), 2200),
                )
            } else {
                (
                    sample_goal.to_string(),
                    sample_plan.to_string(),
                    sample_sql.to_string(),
                )
            };
            let rendered = render_template_single_pass(
                &raw_template,
                &[
                    ("user_goal", &spec_goal),
                    ("execution_plan", &spec_plan),
                    ("sql_schema_draft", &spec_sql),
                    ("task_summary", &task_summary),
                ],
            );
            Ok(PromptPreviewResponse {
                template_id: meta.id.to_string(),
                source: source.to_string(),
                raw_template,
                rendered_prompt: rendered,
                system_guard: String::new(),
                dir_profile: None,
            })
        }
        TPL_SQL_DESIGN_INITIAL | TPL_SQL_DESIGN_REVISE => {
            let profile = inspect_dir_profile(Path::new(sql_wd));
            let hint = profile.to_hint();
            let fb = feedback_override
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("(Example feedback: add SORT_NO ordering and REMARK notes columns)");
            let rendered = render_template_single_pass(
                &raw_template,
                &[
                    ("user_goal", sample_goal),
                    ("execution_plan", sample_plan),
                    ("working_dir", sql_wd),
                    ("dir_profile_hint", &hint),
                    ("feedback", fb),
                    ("sql_schema_draft", sample_sql),
                ],
            );
            let (guard, _) = render_sys_guard_with_source(
                true,
                sql_wd,
                "preview",
                &hint,
                run_overrides,
                global_templates,
            );
            Ok(PromptPreviewResponse {
                template_id: meta.id.to_string(),
                source: source.to_string(),
                raw_template,
                rendered_prompt: rendered,
                system_guard: guard,
                dir_profile: Some(profile),
            })
        }
        TPL_SYS_GUARD_READONLY | TPL_SYS_GUARD_COLLAB => {
            let profile = inspect_dir_profile(Path::new(sql_wd));
            let hint = profile.to_hint();
            let rendered = render_template_single_pass(
                &raw_template,
                &[
                    ("working_dir", sql_wd),
                    ("session_id", "preview-session"),
                    ("dir_profile_hint", &hint),
                ],
            );
            Ok(PromptPreviewResponse {
                template_id: meta.id.to_string(),
                source: source.to_string(),
                raw_template,
                rendered_prompt: rendered,
                system_guard: String::new(),
                dir_profile: Some(profile),
            })
        }
        TPL_WORKER_PIPELINE | TPL_WORKER_TRIAGE | TPL_WORKER_REVISION => {
            let fallback_task = TeamTask {
                id: "preview_task".to_string(),
                run_id: run.map(|r| r.id.clone()).unwrap_or_default(),
                domain: domain_hint.unwrap_or("backend").to_string(),
                title: "Example implementation task".to_string(),
                description: "Implement repository APIs, validation, and contract delivery"
                    .to_string(),
                acceptance_criteria: "Build succeeds and API contracts match exactly".to_string(),
                depends_on: Vec::new(),
                wave: 1,
                sort_order: 0,
                project_slot_id: String::new(),
                project_name: "Example project".to_string(),
                avatar_id: String::new(),
                working_dir: sql_wd.to_string(),
                project_hash: String::new(),
                agent_id: "none".to_string(),
                agent_label: String::new(),
                model: String::new(),
                session_id: String::new(),
                custom_prompt: String::new(),
                images: Vec::new(),
                revision_note: if template_id == TPL_WORKER_REVISION {
                    "Rename API route to /api/v2/announcements and publish updated contract"
                        .to_string()
                } else {
                    String::new()
                },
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
                updated_at: String::new(),
                finished_at: String::new(),
            };
            let mut preview_task = target_task.unwrap_or(&fallback_task).clone();
            if let Some(domain) = explicit_domain {
                preview_task.domain = domain.to_string();
            }
            if let Some(wd) = explicit_wd {
                preview_task.working_dir = wd.to_string();
            }
            if template_id == TPL_WORKER_REVISION && preview_task.revision_note.trim().is_empty() {
                preview_task.revision_note = feedback_override
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("Apply incremental changes and sync updated contract")
                    .to_string();
            }
            let t = &preview_task;
            let dummy_run;
            let effective_run = match run {
                Some(r) => r,
                None => {
                    dummy_run = TeamRun {
                        id: "preview_run".to_string(),
                        title: "Example team task".to_string(),
                        user_goal: sample_goal.to_string(),
                        mode: if template_id == TPL_WORKER_TRIAGE {
                            "triage"
                        } else {
                            "pipeline"
                        }
                        .to_string(),
                        status: "draft".to_string(),
                        stage: "team_binding".to_string(),
                        requires_db: true,
                        execution_plan: sample_plan.to_string(),
                        clarifications: Vec::new(),
                        sql_schema_draft: sample_sql.to_string(),
                        interface_spec: String::new(),
                        delivery_sql: String::new(),
                        sql_working_dir: String::new(),
                        sql_agent_id: "none".to_string(),
                        sql_model: String::new(),
                        sql_session_id: String::new(),
                        prompt_overrides: BTreeMap::new(),
                        goal_images: Vec::new(),
                        bound_projects: Vec::new(),
                        revision: 1,
                        auto_verify: true,
                        max_repairs: 2,
                        lead_model: String::new(),
                        lead_agent_id: "none".to_string(),
                        lead_session_id: String::new(),
                        current_round_no: 1,
                        source_triage_id: String::new(),
                        synthesis_report: String::new(),
                        created_at: String::new(),
                        updated_at: String::new(),
                        finished_at: String::new(),
                    };
                    &dummy_run
                }
            };
            let dep_set: HashSet<String> = t.depends_on.iter().cloned().collect();
            let has_dependents = all_tasks
                .iter()
                .any(|other| other.depends_on.iter().any(|d| d == &t.id));
            let up_ctrs: Vec<TeamContract> = contracts
                .iter()
                .filter(|c| dep_set.contains(&c.from_task_id))
                .cloned()
                .collect();
            let up_excerpts: Vec<(String, String)> = all_tasks
                .iter()
                .filter(|x| dep_set.contains(&x.id))
                .map(|x| {
                    let s = if !x.contract_summary.trim().is_empty() {
                        x.contract_summary.clone()
                    } else {
                        x.last_output_excerpt.clone()
                    };
                    (format!("{} - {}", domain_label(&x.domain), x.title), s)
                })
                .collect();
            let (rendered, final_src, final_raw) = render_worker_template(
                template_id,
                effective_run,
                t,
                has_dependents,
                &up_ctrs,
                &up_excerpts,
                global_templates,
                draft_template,
                compact,
            );
            let mut guard = if template_id == TPL_WORKER_TRIAGE {
                render_sys_guard_with_source(
                    true,
                    &t.working_dir,
                    "preview",
                    "",
                    run_overrides,
                    global_templates,
                )
                .0
            } else if t.domain == "sql" {
                render_sql_delivery_sys_guard(&t.working_dir)
            } else {
                render_sys_guard_with_source(
                    false,
                    &t.working_dir,
                    "preview",
                    "",
                    run_overrides,
                    global_templates,
                )
                .0
            };
            let teammates_line = format_teammates_line(all_tasks, &t.id);
            if !teammates_line.is_empty() {
                guard.push('\n');
                guard.push_str(&teammates_line);
            }
            Ok(PromptPreviewResponse {
                template_id: meta.id.to_string(),
                source: final_src.to_string(),
                raw_template: final_raw,
                rendered_prompt: rendered,
                system_guard: guard,
                dir_profile: None,
            })
        }
        TPL_MEMBER_NOTE => {
            let t_title = target_task
                .map(|t| t.title.as_str())
                .unwrap_or("Example member task");
            let d_label = domain_label(domain_hint.unwrap_or("backend"));
            let p_name = target_task
                .map(|t| t.project_name.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("Example project");
            let wd = sql_wd;
            let note = feedback_override
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("Add null parameter validation and return standard error codes");
            let rendered = render_template_single_pass(
                &raw_template,
                &[
                    ("note", note),
                    ("task_title", t_title),
                    ("domain_label", d_label),
                    ("project_name", p_name),
                    ("working_dir", wd),
                ],
            );
            Ok(PromptPreviewResponse {
                template_id: meta.id.to_string(),
                source: source.to_string(),
                raw_template,
                rendered_prompt: rendered,
                system_guard: String::new(),
                dir_profile: None,
            })
        }
        TPL_VERIFIER_GATE => {
            let t_title = target_task
                .map(|t| t.title.as_str())
                .unwrap_or("Backend API implementation");
            let t_dom = domain_hint.unwrap_or("backend");
            let t_desc = target_task
                .map(|t| t.description.as_str())
                .unwrap_or("Implement business APIs");
            let t_acc = target_task
                .map(|t| t.acceptance_criteria.as_str())
                .unwrap_or("Build succeeds");
            let v_sql = if compact && draft_template.is_none() {
                truncate_chars_safe(&extract_compact_sql_ddl(sample_sql), 900)
            } else {
                sample_sql.to_string()
            };
            let raw_spec = run
                .map(|r| r.interface_spec.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("(none)");
            let v_spec = if compact && draft_template.is_none() && raw_spec != "(none)" {
                truncate_chars_safe(raw_spec, 1000)
            } else {
                raw_spec.to_string()
            };
            let rendered = render_template_single_pass(
                &raw_template,
                &[
                    ("task_title", t_title),
                    ("domain", t_dom),
                    ("task_description", t_desc),
                    ("acceptance_criteria", t_acc),
                    ("approved_sql", &v_sql),
                    ("locked_interface_spec", &v_spec),
                    (
                        "upstream_contracts",
                        "(Preview: upstream contracts are injected at runtime)",
                    ),
                    (
                        "published_contract",
                        "(Preview: member published contract is injected at runtime)",
                    ),
                    (
                        "touched_files_snippets",
                        "(Preview: modified file snippets are read at runtime)",
                    ),
                    (
                        "worker_output",
                        "(Preview: member final output is injected at runtime)",
                    ),
                ],
            );
            Ok(PromptPreviewResponse {
                template_id: meta.id.to_string(),
                source: source.to_string(),
                raw_template,
                rendered_prompt: rendered,
                system_guard: String::new(),
                dir_profile: None,
            })
        }
        TPL_WORKER_REPAIR => {
            let t_acc = target_task
                .map(|t| t.acceptance_criteria.as_str())
                .unwrap_or("Build succeeds and contracts match");
            let rendered = render_template_single_pass(
                &raw_template,
                &[
                    ("repair_attempt", "1"),
                    ("max_repairs", "2"),
                    (
                        "verifier_summary",
                        "(Example verdict: response field names do not match the contract)",
                    ),
                    (
                        "repair_instructions",
                        "(Example repair: rename userName to nickName)",
                    ),
                    ("acceptance_criteria", t_acc),
                    ("working_dir", sql_wd),
                ],
            );
            Ok(PromptPreviewResponse {
                template_id: meta.id.to_string(),
                source: source.to_string(),
                raw_template,
                rendered_prompt: rendered,
                system_guard: String::new(),
                dir_profile: None,
            })
        }
        TPL_TRIAGE_SYNTHESIS => {
            let findings = if all_tasks.is_empty() {
                "## [Backend] Example investigation evidence\n(Findings are populated at runtime)"
                    .to_string()
            } else {
                all_tasks
                    .iter()
                    .map(|t| {
                        format!(
                            "## [{}] {} (`{}`)\n{}",
                            domain_label(&t.domain),
                            t.title,
                            t.working_dir,
                            t.last_output_excerpt
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n\n")
            };
            let rendered = render_template_single_pass(
                &raw_template,
                &[("user_goal", sample_goal), ("findings", &findings)],
            );
            Ok(PromptPreviewResponse {
                template_id: meta.id.to_string(),
                source: source.to_string(),
                raw_template,
                rendered_prompt: rendered,
                system_guard: String::new(),
                dir_profile: None,
            })
        }
        TPL_PEER_CONSULTATION => {
            let rendered = render_template_single_pass(
                &raw_template,
                &[
                    ("target_badge", domain_label(domain_hint.unwrap_or("backend"))),
                    ("question", "(Example question: what is the status field type in the paginated users API?)"),
                    ("contracts_text", "(Preview: published contracts are injected at runtime)"),
                    ("peer_excerpt", "(Preview: latest peer output is injected at runtime)"),
                    ("code_evidence", "(Preview: peer source evidence is retrieved at runtime)"),
                ],
            );
            Ok(PromptPreviewResponse {
                template_id: meta.id.to_string(),
                source: source.to_string(),
                raw_template,
                rendered_prompt: rendered,
                system_guard: String::new(),
                dir_profile: None,
            })
        }
        _ => Err(format!("未实现的提示词模板: {template_id}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run() -> TeamRun {
        serde_json::from_value(serde_json::json!({
            "id": "r", "title": "Run", "userGoal": "用户数据 {{wave}}\n\n\n"
        }))
        .unwrap()
    }

    fn task() -> TeamTask {
        serde_json::from_value(serde_json::json!({
            "id": "t", "runId": "r", "title": "Task", "domain": "backend",
            "model": "",
            "sessionId": "",
            "customPrompt": "",
            "images": [],
            "revisionNote": "",
            "workingDir": "task-dir"
        }))
        .unwrap()
    }

    #[test]
    fn registry_unique_and_all_placeholders_render_in_preview() {
        let mut ids = HashSet::new();
        for meta in PROMPT_REGISTRY {
            assert!(ids.insert(meta.id), "duplicate {}", meta.id);
            assert!(
                !meta
                    .default_template
                    .chars()
                    .any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)),
                "core template {}",
                meta.id
            );
            let vars: Vec<_> = meta
                .placeholders
                .iter()
                .map(|key| (*key, "VALUE"))
                .collect();
            let rendered = render_template_single_pass(meta.default_template, &vars);
            assert!(
                !rendered.contains("{{"),
                "undeclared placeholder in {}",
                meta.id
            );
            // Exercise even optional placeholders not used in the built-in text.
            let draft = meta
                .placeholders
                .iter()
                .map(|k| format!("{{{{{k}}}}}"))
                .collect::<Vec<_>>()
                .join("|");
            let preview = preview_role_prompt(
                meta.id,
                None,
                None,
                &[],
                None,
                &[],
                &[],
                &BTreeMap::new(),
                Some(&draft),
                None,
                None,
                "",
                true,
            )
            .unwrap();
            assert!(
                !preview.rendered_prompt.contains("{{"),
                "unbound preview placeholder in {}",
                meta.id
            );
        }
    }

    #[test]
    fn single_pass_preserves_values_whitespace_and_unknown_tokens() {
        let value = " \n```vue\n{{wave}}\n\n\n```\r\n ";
        assert_eq!(
            render_template_single_pass("{{user_goal}}", &[("user_goal", value), ("wave", "9")]),
            value
        );
        assert_eq!(
            render_template_single_pass(" {{unknown}} {{ not-a-key }} {{unfinished", &[]),
            " {{unknown}} {{ not-a-key }} {{unfinished"
        );
    }

    #[test]
    fn override_hierarchy_and_explicit_worker_preview() {
        let mut r = run();
        r.mode = "triage".into();
        let mut t = task();
        let mut globals = BTreeMap::new();
        globals.insert(TPL_WORKER_PIPELINE.into(), "global".into());
        globals.insert(
            format!("{TPL_WORKER_PIPELINE}:backend"),
            "global-domain".into(),
        );
        assert_eq!(
            resolve_effective_template(
                TPL_WORKER_PIPELINE,
                Some("backend"),
                Some(&r.prompt_overrides),
                &globals
            )
            .0,
            "global-domain"
        );
        r.prompt_overrides
            .insert(TPL_WORKER_PIPELINE.into(), "run".into());
        assert_eq!(
            resolve_effective_template(
                TPL_WORKER_PIPELINE,
                Some("backend"),
                Some(&r.prompt_overrides),
                &globals
            )
            .0,
            "run"
        );
        r.prompt_overrides.insert(
            format!("{TPL_WORKER_PIPELINE}:backend"),
            "run-domain {{working_dir}}".into(),
        );
        let preview = preview_role_prompt(
            TPL_WORKER_PIPELINE,
            None,
            Some(&r),
            &[],
            Some(&t),
            &[],
            &[],
            &globals,
            None,
            Some("override-dir"),
            None,
            "cwd",
            true,
        )
        .unwrap();
        assert_eq!(preview.rendered_prompt, "run-domain override-dir");
        assert_eq!(preview.source, "run_override");
        assert!(preview.system_guard.starts_with("TEAM COLLABORATION"));
        t.custom_prompt = " \ncustom {{user_goal}}\n\n\n ".into();
        let actual =
            render_worker_prompt_with_source(&r, &t, false, &[], &[], &globals, None, true);
        assert_eq!(actual.1, "task_custom");
        assert_eq!(actual.0, format!(" \ncustom {}\n\n\n ", r.user_goal));
        let preview = preview_role_prompt(
            TPL_WORKER_PIPELINE,
            None,
            Some(&r),
            &[],
            Some(&t),
            &[],
            &[],
            &globals,
            Some(" draft {{working_dir}} "),
            Some("override-dir"),
            None,
            "cwd",
            true,
        )
        .unwrap();
        assert_eq!(preview.source, "custom_preview");
        assert_eq!(preview.rendered_prompt, " draft override-dir ");
        assert_eq!(
            resolve_effective_template(TPL_WORKER_TRIAGE, None, None, &BTreeMap::new()).1,
            "default"
        );
    }

    #[test]
    fn preview_domain_resolution_preserves_precedence_and_source() {
        let mut r = run();
        let t = task();
        let mut globals = BTreeMap::new();
        globals.insert(
            format!("{TPL_WORKER_PIPELINE}:frontend"),
            "global frontend {{domain}}".into(),
        );
        r.prompt_overrides
            .insert(TPL_WORKER_PIPELINE.into(), "run base {{domain}}".into());
        let preview = preview_role_prompt(
            TPL_WORKER_PIPELINE,
            Some("frontend"),
            Some(&r),
            &[],
            Some(&t),
            &[],
            &[],
            &globals,
            None,
            None,
            None,
            "",
            true,
        )
        .unwrap();
        assert_eq!(preview.rendered_prompt, "run base frontend");
        assert_eq!(preview.raw_template, "run base {{domain}}");
        assert_eq!(preview.source, "run_override");
        r.prompt_overrides.clear();
        let preview = preview_role_prompt(
            TPL_WORKER_PIPELINE,
            Some("frontend"),
            Some(&r),
            &[],
            Some(&t),
            &[],
            &[],
            &globals,
            None,
            None,
            None,
            "",
            true,
        )
        .unwrap();
        assert_eq!(preview.rendered_prompt, "global frontend frontend");
        assert_eq!(preview.source, "global_template");
        // With no task, the fallback worker must use the explicit domain too.
        let preview = preview_role_prompt(
            TPL_WORKER_PIPELINE,
            Some("frontend"),
            None,
            &[],
            None,
            &[],
            &[],
            &globals,
            None,
            None,
            None,
            "",
            true,
        )
        .unwrap();
        assert_eq!(preview.rendered_prompt, "global frontend frontend");
        assert_eq!(t.domain, "backend");
    }

    #[test]
    fn preview_sql_defaults_to_sql_and_non_domain_roles_ignore_task_domain() {
        let t = task();
        for id in [TPL_SQL_DESIGN_INITIAL, TPL_SQL_DESIGN_REVISE] {
            let globals = BTreeMap::from([
                (id.to_string(), "base".to_string()),
                (format!("{id}:sql"), "sql domain".to_string()),
                (format!("{id}:backend"), "wrong task domain".to_string()),
            ]);
            for target in [None, Some(&t)] {
                let preview = preview_role_prompt(
                    id,
                    None,
                    None,
                    &[],
                    target,
                    &[],
                    &[],
                    &globals,
                    None,
                    Some(""),
                    None,
                    "",
                    true,
                )
                .unwrap();
                assert_eq!(preview.raw_template, "sql domain");
                assert_eq!(preview.source, "global_template");
            }
        }
        for id in [
            TPL_SYS_GUARD_READONLY,
            TPL_SYS_GUARD_COLLAB,
            TPL_TRIAGE_SYNTHESIS,
        ] {
            let globals = BTreeMap::from([
                (id.to_string(), "base".to_string()),
                (format!("{id}:backend"), "wrong domain".to_string()),
            ]);
            let preview = preview_role_prompt(
                id,
                None,
                None,
                &[],
                Some(&t),
                &[],
                &[],
                &globals,
                None,
                None,
                None,
                "",
                true,
            )
            .unwrap();
            assert_eq!(preview.raw_template, "base");
            assert_eq!(preview.source, "global_template");
        }
    }

    #[test]
    fn preview_member_verifier_and_repair_use_explicit_or_task_domain() {
        let t = task();
        for id in [TPL_MEMBER_NOTE, TPL_VERIFIER_GATE, TPL_WORKER_REPAIR] {
            let globals = BTreeMap::from([
                (format!("{id}:backend"), "task domain".to_string()),
                (format!("{id}:frontend"), "explicit domain".to_string()),
            ]);
            for (domain, expected) in [(None, "task domain"), (Some("frontend"), "explicit domain")]
            {
                let preview = preview_role_prompt(
                    id,
                    domain,
                    None,
                    &[],
                    Some(&t),
                    &[],
                    &[],
                    &globals,
                    None,
                    None,
                    None,
                    "",
                    true,
                )
                .unwrap();
                assert_eq!(preview.raw_template, expected);
                assert_eq!(preview.source, "global_template");
            }
        }
    }

    #[test]
    fn compact_mode_extracts_ddl_and_skips_sql_for_client_when_spec_present() {
        let mut r = run();
        r.user_goal = "a".repeat(500);
        r.sql_schema_draft = "### 1. 说明\n长篇表格\n```sql\nCREATE TABLE sys_demo (id INT);\n```\n### 2. 字段解释\n| a | b |\n| - | - |".into();
        r.interface_spec = "GET /api/demo -> {id, name}".into();

        let mut be = task();
        be.domain = "backend".into();
        be.description = "Implement demo API".into();
        let (be_prompt, _, _) =
            render_worker_prompt_with_source(&r, &be, true, &[], &[], &BTreeMap::new(), None, true);
        assert!(be_prompt.contains("CREATE TABLE sys_demo"));
        assert!(!be_prompt.contains("长篇表格"));
        assert!(be_prompt.contains("...[truncated]..."));
        assert!(!be_prompt.contains("\n\n\n"));

        let mut fe = task();
        fe.domain = "frontend".into();
        fe.description = "Implement demo page".into();
        let (fe_prompt, _, _) = render_worker_prompt_with_source(
            &r,
            &fe,
            false,
            &[],
            &[],
            &BTreeMap::new(),
            None,
            true,
        );
        assert!(!fe_prompt.contains("CREATE TABLE sys_demo"));
        assert!(fe_prompt.contains("GET /api/demo"));

        // Non-compact retains full SQL even for frontend
        let (fe_full, _, _) = render_worker_prompt_with_source(
            &r,
            &fe,
            false,
            &[],
            &[],
            &BTreeMap::new(),
            None,
            false,
        );
        assert!(fe_full.contains("CREATE TABLE sys_demo"));

        // Compact strips redundant legacy fallback sections from interface_spec
        let mut r_legacy = run();
        r_legacy.interface_spec = "### 约定\n\n#### 1. 参考执行计划\n长篇计划\n\n#### 2. 已确认数据库表结构\n9000字废话\n\n#### 3. 协作分工\n后端做接口\n\n#### 4. 统一接口契约要点\nGET /api/ok".into();
        let (fe_legacy, _, _) = render_worker_prompt_with_source(
            &r_legacy,
            &fe,
            false,
            &[],
            &[],
            &BTreeMap::new(),
            None,
            true,
        );
        assert!(!fe_legacy.contains("9000字废话"));
        assert!(fe_legacy.contains("GET /api/ok"));
    }

    #[test]
    fn revision_prompt_and_member_images_override_baseline_spec() {
        let mut r = run();
        r.interface_spec = "OLD GET /api/old-notice".into();
        let mut t = task();
        t.custom_prompt = "Old v1 custom prompt".into();
        t.revision_note = "Rename route to /api/system/announcements".into();
        t.images = vec![super::super::types::TeamImage {
            media_type: "image/png".into(),
            data: "IMG".into(),
        }];
        let (rendered, src, _) =
            render_worker_prompt_with_source(&r, &t, true, &[], &[], &BTreeMap::new(), None, true);
        assert_eq!(src, "default");
        assert!(rendered.contains("Incremental Revision"));
        assert!(rendered.contains("Rename route to /api/system/announcements"));
        assert!(rendered.contains("Member-specific reference image(s) attached (1 image(s))"));
        assert!(rendered.contains("Historical Baseline Spec"));
        assert!(!rendered.contains("Old v1 custom prompt"));
    }

    #[test]
    fn sql_revision_prompt_stays_compact_and_omits_archived_scope_and_stale_baseline() {
        let mut r = run();
        r.interface_spec = format!("HUGE_REST_API_SPEC {}", "x".repeat(2000));
        r.sql_schema_draft = format!(
            "```sql\nCREATE TABLE dbo.Old_Round1_Table (ID INT); -- {}\n```",
            "y".repeat(2000)
        );
        let mut t = task();
        t.domain = "sql".into();
        t.project_name = "SQL增量脚本".into();
        t.title = "数据库增量改表脚本 (SQL)".into();
        t.description = format!(
            "产出报表中心增量 SQL 脚本。\n[已完成改造 2026-11-28] 第一期历史记录 {}\n[已完成改造 2026-11-29] 第二期历史记录 {}",
            "a".repeat(800),
            "b".repeat(800)
        );
        t.touched_files = (1..=20).map(|i| format!("sql/file_{i:02}.sql")).collect();
        t.revision_note = "修复 05.工资 报表与部门明细汇总口径差额".into();

        let (rendered, src, _) =
            render_worker_prompt_with_source(&r, &t, false, &[], &[], &BTreeMap::new(), None, true);
        assert_eq!(src, "default");
        assert!(rendered.contains("修复 05.工资 报表与部门明细汇总口径差额"));
        assert!(rendered.contains("产出报表中心增量 SQL 脚本。"));
        assert!(!rendered.contains("第一期历史记录"));
        assert!(!rendered.contains("第二期历史记录"));
        assert!(!rendered.contains("HUGE_REST_API_SPEC"));
        assert!(!rendered.contains("Old_Round1_Table"));
        assert!(rendered.contains("(+5 earlier)"));
        assert!(
            rendered.chars().count() < 1200,
            "SQL revision prompt should stay compact, got {} chars:\n{}",
            rendered.chars().count(),
            rendered
        );
    }

    struct TempDir(std::path::PathBuf);
    impl TempDir {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "zap-prompts-{}-{stamp}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn empty_readme_sql_and_bounded_profiles() {
        assert_eq!(
            inspect_dir_profile(Path::new("")).kind,
            DirProfileKind::Missing
        );
        let tmp = TempDir::new();
        let empty = inspect_dir_profile(&tmp.0);
        assert_eq!(empty.kind, DirProfileKind::Empty);
        assert_eq!(empty.scanned_files, 0);
        assert!(!empty.truncated);
        std::fs::write(tmp.0.join("README.md"), "reference only").unwrap();
        let readme = inspect_dir_profile(&tmp.0);
        assert_eq!(readme.scanned_files, 1);
        assert!(readme.to_hint().contains("does not establish"));
        for name in ["z.sql", "a.sql"] {
            std::fs::write(tmp.0.join(name), "SELECT 1;").unwrap();
        }
        let sql = inspect_dir_profile(&tmp.0);
        assert_eq!(sql.kind, DirProfileKind::SqlOnly);
        assert_eq!(sql.sample_sql_files, vec!["a.sql", "z.sql"]);
        assert!(sql.to_hint().contains("observed SQL: 2"));
        assert!(!sql.to_hint().contains("Inspect relevant existing source"));
        for i in 0..110 {
            std::fs::create_dir(tmp.0.join(format!("dir{i:03}"))).unwrap();
        }
        let bounded = inspect_dir_profile(&tmp.0);
        assert!(bounded.truncated);
        assert!(bounded.scanned_dirs <= 100);
        assert_eq!(
            bounded.sample_sql_files,
            inspect_dir_profile(&tmp.0).sample_sql_files
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_do_not_escape_scan_root() {
        let root = TempDir::new();
        let outside = TempDir::new();
        std::fs::write(outside.0.join("secret.sql"), "SELECT 1;").unwrap();
        std::os::unix::fs::symlink(&outside.0, root.0.join("linked")).unwrap();
        let profile = inspect_dir_profile(&root.0);
        assert_eq!(profile.sql_count, 0);
        assert!(profile.truncated);
        assert_eq!(
            inspect_dir_profile(&root.0.join("linked")).kind,
            DirProfileKind::Missing
        );
    }
}
