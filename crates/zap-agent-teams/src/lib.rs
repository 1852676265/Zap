//! `zap-agent-teams` 跨项目多智能体协作常驻引擎（方案 B：外部插件 UI + Rust 守护进程常驻编排）。
//!
//! 职责模块拆分：
//! - `types`：领域模型、乐观锁版本号、attempt_id 栅栏与 Kahn DAG 波次拓扑切分
//! - `schema`：SQLite WAL 账本建表与索引迁移
//! - `store`：持久化连接池、CAS 草稿保存、attempt 栅栏提交与重启孤儿自愈
//! - `tools`：团队子会话按需挂载工具（`team_publish_contract` 契约发布 + `team_ask_peer` 跨仓库只读问询）
//! - `planner`：AI 主控拆单规划、默认项目与专属记忆智能体智能匹配、联合会诊转修复流水线
//! - `prompts`：全角色提示词模板注册中心、目录特征感知器与多层级覆写安全渲染
//! - `runner`：波次并发调度、独立验收闸门、最多 `max_repairs` 次自动打回返工与跨库会诊报告汇总
//! - `rpc`：面向外部插件 `@zap/agent-teams` 的 `teams:*` 统一 RPC 路由

pub mod host;
mod lead_jobs;
mod planner;
mod prompts;
mod rpc;
mod runner;
mod schema;
mod sessions;
mod store;
mod tools;
mod types;

pub use host::{
    HostChildTurnEvent, HostChildTurnObserver, HostChildTurnRequest, HostModelInfo,
    HostProjectInfo, TeamHost,
};
pub use rpc::handle_rpc;
pub use tools::apply_session_team_tools;
pub use types::{
    compute_and_assign_waves, RoleBindingPreset, TeamContract, TeamEvent, TeamGlobalConfig,
    TeamRound, TeamRoundTaskSnapshot, TeamRun, TeamRunDetail, TeamTask,
};

#[cfg(test)]
mod tests {
    use super::store::{
        append_task_note_conn, append_tasks_to_run_conn, build_round_task_snapshot,
        claim_task_attempt_conn, create_run_with_tasks_conn, finalize_round_delivery_conn,
        finish_task_fenced_conn, load_run_conn, load_run_detail_conn,
        load_task_statuses_by_run_conn, schedule_revision_conn, setup_mem_team_db,
        update_run_delivery_conn, update_run_draft_cas_conn, upsert_contract_conn,
        RevisionRoundOptions, RevisionTaskTarget, RunDraftExtras,
    };
    use super::types::{
        compute_and_assign_waves, TeamContract, TeamImage, TeamRound, TeamRun, TeamTask,
    };

    fn dummy_task(id: &str, domain: &str, deps: Vec<&str>) -> TeamTask {
        TeamTask {
            id: id.to_string(),
            run_id: "r1".to_string(),
            domain: domain.to_string(),
            title: format!("Task {id}"),
            description: String::new(),
            acceptance_criteria: String::new(),
            depends_on: deps.into_iter().map(str::to_string).collect(),
            wave: 1,
            sort_order: 0,
            project_slot_id: String::new(),
            project_name: String::new(),
            avatar_id: String::new(),
            working_dir: "D:/Projects/Zap".to_string(),
            project_hash: "abc".to_string(),
            agent_id: "backend".to_string(),
            agent_label: "⚙ Backend".to_string(),
            model: String::new(),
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
            updated_at: "2026-11-18 10:00:00".to_string(),
            finished_at: String::new(),
        }
    }

    fn persistence_run() -> TeamRun {
        serde_json::from_value(serde_json::json!({
            "id": "r1", "title": "roundtrip", "userGoal": "goal",
            "sqlWorkingDir": "/team/old", "sqlAgentId": "sql-agent",
            "sqlModel": "sql-model", "sqlSessionId": "sql-session",
            "promptOverrides": {"sql_design": "run-template"},
            "executionPlan": "plan", "sqlSchemaDraft": "schema",
            "interfaceSpec": "api", "deliverySql": "delivery"
        }))
        .unwrap()
    }

    #[test]
    fn templates_bindings_and_custom_prompt_roundtrip_and_cas() {
        use super::store::*;
        let mut conn = setup_mem_team_db();
        let mut cfg = super::types::TeamGlobalConfig::default();
        cfg.prompt_templates
            .insert("sql_design".into(), "global-template".into());
        cfg.prompt_templates.insert("empty".into(), " ".into());
        save_config_conn(&conn, &cfg).unwrap();
        let loaded_cfg = load_config_conn(&conn);
        assert_eq!(
            loaded_cfg.prompt_templates.get("sql_design").unwrap(),
            "global-template"
        );
        assert!(!loaded_cfg.prompt_templates.contains_key("empty"));
        let run = persistence_run();
        let mut task = dummy_task("t1", "backend", vec![]);
        task.custom_prompt = "task-specific prompt".into();
        task.session_id = "db-session".into();
        task.attempt = 3;
        task.attempt_id = "db-attempt".into();
        task.status = "completed".into();
        task.contract_summary = "old-contract".into();
        task.verify_verdict = "passed".into();
        task.touched_files = vec!["old.rs".into()];
        create_run_with_tasks_conn(&mut conn, &run, &[task.clone()]).unwrap();
        let loaded = load_run_detail_conn(&conn, "r1", 0).unwrap().unwrap();
        assert_eq!(loaded.run.sql_session_id, "sql-session");
        assert_eq!(loaded.run.sql_agent_id, "sql-agent");
        assert_eq!(loaded.run.sql_model, "sql-model");
        assert_eq!(loaded.run.execution_plan, "plan");
        assert_eq!(loaded.run.sql_schema_draft, "schema");
        assert_eq!(loaded.run.interface_spec, "api");
        assert_eq!(loaded.run.delivery_sql, "delivery");
        assert_eq!(loaded.run.prompt_overrides, run.prompt_overrides);
        assert_eq!(
            list_runs_conn(&conn, 10).unwrap()[0].prompt_overrides,
            run.prompt_overrides
        );
        assert_eq!(loaded.tasks[0].custom_prompt, task.custom_prompt);
        assert_eq!(
            load_task_conn(&conn, "t1").unwrap().unwrap().attempt_id,
            "db-attempt"
        );
        let mut client = task.clone();
        client.session_id = "injected".into();
        client.attempt_id = "injected".into();
        client.verify_verdict = "injected".into();
        update_run_draft_cas_conn(
            &mut conn,
            "r1",
            Some(1),
            "",
            true,
            2,
            "",
            None,
            &[client.clone()],
            &RunDraftExtras::default(),
        )
        .unwrap();
        let kept = load_run_detail_conn(&conn, "r1", 0).unwrap().unwrap();
        assert_eq!(kept.tasks[0].session_id, "db-session");
        assert_eq!(kept.tasks[0].attempt_id, "db-attempt");
        assert_eq!(kept.tasks[0].verify_verdict, "passed");
        assert_eq!(kept.run.sql_session_id, "sql-session");
        assert_eq!(kept.run.prompt_overrides, run.prompt_overrides);
        upsert_contract_conn(&conn, "r1", "t1", "backend", "old", "old", "").unwrap();
        let rev = load_run_conn(&conn, "r1").unwrap().unwrap().revision;
        client.working_dir = "/team/new".into();
        let empty = std::collections::BTreeMap::new();
        update_run_draft_cas_conn(
            &mut conn,
            "r1",
            Some(rev),
            "",
            true,
            2,
            "",
            None,
            &[client],
            &RunDraftExtras {
                sql_working_dir: Some("/team/new"),
                sql_agent_id: Some(""),
                sql_model: Some(""),
                interface_spec: None,
                prompt_overrides: Some(&empty),
                lead_agent_id: None,
                clarifications: None,
            },
        )
        .unwrap();
        let reset = load_run_detail_conn(&conn, "r1", 0).unwrap().unwrap();
        assert!(reset.run.sql_session_id.is_empty());
        assert!(reset.run.sql_model.is_empty());
        assert_eq!(reset.run.sql_agent_id, "none");
        assert!(reset.run.prompt_overrides.is_empty());
        let t = &reset.tasks[0];
        assert!(t.session_id.is_empty() && t.attempt_id.is_empty());
        assert!(t.touched_files.is_empty() && t.contract_summary.is_empty());
        assert!(t.verify_verdict.is_empty() && t.last_output_excerpt.is_empty());
        assert!(t.project_hash.is_empty() && t.started_at.is_empty() && t.finished_at.is_empty());
        assert_eq!(t.status, "pending");
        assert_eq!(t.attempt, 0);
        assert!(reset.contracts.is_empty());
        assert!(!finish_task_fenced_conn(
            &conn,
            "t1",
            "db-attempt",
            "completed",
            "stale",
            None,
            "passed",
            "",
            0,
            &[],
            &[]
        )
        .unwrap());
        update_run_sql_binding_conn(&conn, "r1", None, None, None, Some("new-session")).unwrap();
        update_run_sql_binding_conn(&conn, "r1", Some("/team/next"), None, None, None).unwrap();
        assert!(load_run_conn(&conn, "r1")
            .unwrap()
            .unwrap()
            .sql_session_id
            .is_empty());
    }

    #[test]
    fn schema_migrates_old_prompt_columns_without_losing_rows() {
        let mut conn = setup_mem_team_db();
        create_run_with_tasks_conn(
            &mut conn,
            &persistence_run(),
            &[dummy_task("t1", "backend", vec![])],
        )
        .unwrap();
        conn.execute_batch(
            "ALTER TABLE team_runs DROP COLUMN prompt_overrides_json;
            ALTER TABLE team_tasks DROP COLUMN custom_prompt;
            PRAGMA user_version = 3;",
        )
        .unwrap();
        super::schema::init_schema(&conn).unwrap();
        super::schema::init_schema(&conn).unwrap();
        let detail = load_run_detail_conn(&conn, "r1", 0).unwrap().unwrap();
        assert!(detail.run.prompt_overrides.is_empty());
        assert!(detail.tasks[0].custom_prompt.is_empty());
        assert_eq!(detail.run.sql_session_id, "sql-session");
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, super::schema::CURRENT_SCHEMA_VERSION);
    }

    #[test]
    fn dag_wave_assignment_orders_dependencies_and_detects_cycles() {
        let mut tasks = vec![
            dummy_task("sql1", "sql", vec![]),
            dummy_task("back1", "backend", vec!["sql1"]),
            dummy_task("front1", "frontend", vec!["back1"]),
            dummy_task("doc1", "general", vec![]),
        ];
        let waves = compute_and_assign_waves(&mut tasks).expect("valid DAG");
        assert_eq!(
            waves.get(&1).unwrap(),
            &vec!["sql1".to_string(), "doc1".to_string()]
        );
        assert_eq!(waves.get(&2).unwrap(), &vec!["back1".to_string()]);
        assert_eq!(waves.get(&3).unwrap(), &vec!["front1".to_string()]);

        let mut cyclic = vec![
            dummy_task("a", "backend", vec!["b"]),
            dummy_task("b", "frontend", vec!["a"]),
        ];
        assert!(compute_and_assign_waves(&mut cyclic).is_err());
    }

    #[test]
    fn cas_revision_and_attempt_id_fencing_prevent_stale_overwrites() {
        let mut conn = setup_mem_team_db();
        let run = TeamRun {
            id: "r1".into(),
            title: "RBAC Upgrade".into(),
            user_goal: "Add role table, API, and Vue page".into(),
            mode: "pipeline".into(),
            status: "draft".into(),
            stage: "awaiting_approval".into(),
            requires_db: true,
            execution_plan: String::new(),
            clarifications: Vec::new(),
            sql_schema_draft: String::new(),
            interface_spec: String::new(),
            delivery_sql: String::new(),
            sql_working_dir: String::new(),
            sql_agent_id: "none".to_string(),
            sql_model: String::new(),
            sql_session_id: String::new(),
            prompt_overrides: std::collections::BTreeMap::new(),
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
            created_at: "2026-11-18".into(),
            updated_at: "2026-11-18".into(),
            finished_at: String::new(),
        };
        let tasks = vec![dummy_task("t1", "sql", vec![])];
        create_run_with_tasks_conn(&mut conn, &run, &tasks).unwrap();

        let rev2 = update_run_draft_cas_conn(
            &mut conn,
            "r1",
            Some(1),
            "RBAC Upgrade v2",
            true,
            2,
            "",
            Some(true),
            &tasks,
            &RunDraftExtras::default(),
        )
        .unwrap();
        assert_eq!(rev2, 2);
        assert!(update_run_draft_cas_conn(
            &mut conn,
            "r1",
            Some(1),
            "Stale write",
            true,
            2,
            "",
            Some(true),
            &tasks,
            &RunDraftExtras::default(),
        )
        .is_err());

        let (_, att1) = claim_task_attempt_conn(&conn, "t1", "sess1", "hash1", "running").unwrap();
        let (_, att2) = claim_task_attempt_conn(&conn, "t1", "sess1", "hash1", "running").unwrap();
        assert_ne!(att1, att2);

        // 旧 attempt_id 回写必须被拒绝（返回 false）
        let stale_ok = finish_task_fenced_conn(
            &conn,
            "t1",
            &att1,
            "completed",
            "old output",
            None,
            "passed",
            "",
            0,
            &[],
            &[],
        )
        .unwrap();
        assert!(!stale_ok);

        // 最新 attempt_id 回写成功
        let fresh_ok = finish_task_fenced_conn(
            &conn,
            "t1",
            &att2,
            "completed",
            "new output",
            None,
            "passed",
            "ok",
            1,
            &["schema.sql".to_string()],
            &["schema.sql".to_string()],
        )
        .unwrap();
        assert!(fresh_ok);

        let _ = upsert_contract_conn(
            &conn,
            "r1",
            "t1",
            "sql",
            "sys_role DDL",
            "CREATE TABLE sys_role (...);",
            "",
        )
        .unwrap();
        let detail = load_run_detail_conn(&conn, "r1", 0).unwrap().unwrap();
        assert_eq!(detail.contracts.len(), 1);
        assert_eq!(detail.tasks[0].status, "completed");
        assert_eq!(detail.tasks[0].repair_count, 1);

        // 验证批量进度状态查询与补充指令写入
        let status_map = load_task_statuses_by_run_conn(&conn, &["r1".to_string()]).unwrap();
        assert_eq!(
            status_map.get("r1").unwrap(),
            &vec!["completed".to_string()]
        );

        append_task_note_conn(&conn, "r1", "t1", "请确保补充索引注释").unwrap();
        let detail_after_note = load_run_detail_conn(&conn, "r1", 0).unwrap().unwrap();
        assert!(detail_after_note.tasks[0]
            .description
            .contains("请确保补充索引注释"));
    }

    #[test]
    fn append_tasks_mid_run_preserves_existing_progress_and_updates_spec() {
        let mut conn = setup_mem_team_db();
        let mut run = persistence_run();
        run.status = "running".into();
        run.stage = "executing".into();
        let mut t1 = dummy_task("t1", "backend", vec![]);
        t1.status = "completed".into();
        t1.session_id = "sess-be".into();
        t1.attempt = 1;
        t1.attempt_id = "att-be".into();
        t1.last_output_excerpt = "done api".into();
        let mut t2 = dummy_task("t2", "frontend", vec![]);
        t2.status = "running".into();
        t2.session_id = "sess-fe".into();
        t2.attempt = 1;
        t2.attempt_id = "att-fe".into();

        create_run_with_tasks_conn(&mut conn, &run, &[t1, t2]).unwrap();

        let mut t3 = dummy_task("t3", "mobile", vec!["t1"]);
        t3.project_name = "App".into();
        append_tasks_to_run_conn(
            &mut conn,
            "r1",
            &[t3],
            Some("## App Sync\nGET /api/app/badge"),
            None,
        )
        .unwrap();

        let detail = load_run_detail_conn(&conn, "r1", 0).unwrap().unwrap();
        assert_eq!(detail.run.status, "running");
        assert!(detail.run.interface_spec.contains("GET /api/app/badge"));
        assert_eq!(detail.tasks.len(), 3);
        let kept1 = detail.tasks.iter().find(|t| t.id == "t1").unwrap();
        let kept2 = detail.tasks.iter().find(|t| t.id == "t2").unwrap();
        let added = detail.tasks.iter().find(|t| t.id == "t3").unwrap();
        assert_eq!(kept1.status, "completed");
        assert_eq!(kept1.session_id, "sess-be");
        assert_eq!(kept2.status, "running");
        assert_eq!(kept2.attempt_id, "att-fe");
        assert_eq!(added.status, "pending");
        assert_eq!(added.wave, 2);
    }

    #[test]
    fn schedule_revision_supports_single_and_cascading_updates_with_images_and_archives_on_complete(
    ) {
        let mut conn = setup_mem_team_db();
        let mut run = persistence_run();
        run.status = "completed".into();
        run.stage = "completed".into();

        let mut be = dummy_task("t-be", "backend", vec![]);
        be.status = "completed".into();
        be.session_id = "sess-be".into();
        be.attempt = 1;

        let mut fe_a = dummy_task("t-fe-a", "frontend", vec![]);
        fe_a.status = "completed".into();
        fe_a.session_id = "sess-fea".into();
        fe_a.attempt = 1;

        let mut mob = dummy_task("t-mob", "mobile", vec![]);
        mob.status = "completed".into();
        mob.session_id = "sess-mob".into();
        mob.attempt = 1;

        create_run_with_tasks_conn(&mut conn, &run, &[be, fe_a, mob]).unwrap();

        // Cascading revision: backend changes API route -> frontend A syncs in Wave 2, mobile stays untouched
        let rev_img = TeamImage {
            media_type: "image/png".into(),
            data: "BASE64IMG".into(),
        };
        let outcome = schedule_revision_conn(
            &mut conn,
            "r1",
            &[
                RevisionTaskTarget {
                    task_id: "t-be".into(),
                    note: "把路径改为 /api/system/announcements".into(),
                    images: vec![rev_img.clone()],
                    replace_images: true,
                    extra_depends_on: vec![],
                },
                RevisionTaskTarget {
                    task_id: "t-fe-a".into(),
                    note: "同步修改前端请求路径".into(),
                    images: vec![],
                    replace_images: false,
                    extra_depends_on: vec!["t-be".into()],
                },
            ],
            Some("Updated route: /api/system/announcements"),
            None,
            true,
            &RevisionRoundOptions::default(),
        )
        .unwrap();
        assert!(outcome.starting_new_round);
        let retired_ids: Vec<&str> = outcome
            .retired_sessions
            .iter()
            .map(|r| r.session_id.as_str())
            .collect();
        assert_eq!(
            retired_ids,
            vec!["sess-be", "sess-fea", "sess-mob", "sql-session"]
        );

        let detail = load_run_detail_conn(&conn, "r1", 0).unwrap().unwrap();
        assert_eq!(detail.run.status, "running");
        assert!(detail
            .run
            .interface_spec
            .contains("/api/system/announcements"));
        let be2 = detail.tasks.iter().find(|t| t.id == "t-be").unwrap();
        let fea2 = detail.tasks.iter().find(|t| t.id == "t-fe-a").unwrap();
        let mob2 = detail.tasks.iter().find(|t| t.id == "t-mob").unwrap();
        assert_eq!(be2.status, "pending");
        assert_eq!(be2.wave, 1);
        assert_eq!(be2.images.len(), 1);
        assert_eq!(be2.revision_note, "把路径改为 /api/system/announcements");
        // 开启新一期后，旧期 session_id 必须清空以便新开独立会话，同时保留单调递增的 attempt 供期次归属判定
        assert!(be2.session_id.is_empty());
        assert_eq!(be2.attempt, 1);
        assert_eq!(fea2.status, "pending");
        assert_eq!(fea2.wave, 2);
        assert!(fea2.session_id.is_empty());
        assert!(fea2.depends_on.contains(&"t-be".to_string()));
        assert_eq!(mob2.status, "completed");
        assert!(mob2.session_id.is_empty());
        // 第 1 期存档保留交付内容，同时清空已淘汰的旧 session_id 避免死链接
        let r1_snap = detail.rounds.iter().find(|r| r.round_no == 1).unwrap();
        assert!(r1_snap.tasks.iter().all(|t| t.session_id.is_empty()));

        // Completing the revised backend task clears revision_note and archives it into description
        let (_, att) = claim_task_attempt_conn(&conn, "t-be", "sess-be", "abc", "running").unwrap();
        assert!(finish_task_fenced_conn(
            &conn,
            "t-be",
            &att,
            "completed",
            "Updated routes",
            None,
            "passed",
            "ok",
            0,
            &["AnnouncementController.java".into()],
            &["AnnouncementController.java".into()],
        )
        .unwrap());
        let after = load_run_detail_conn(&conn, "r1", 0).unwrap().unwrap();
        let be_done = after.tasks.iter().find(|t| t.id == "t-be").unwrap();
        assert!(be_done.revision_note.is_empty());
        assert!(be_done.description.contains("已完成改造"));
        assert!(be_done.description.contains("/api/system/announcements"));
    }

    #[test]
    fn update_run_delivery_appends_incremental_sql_without_overwriting_phase1() {
        let mut conn = setup_mem_team_db();
        let mut run = persistence_run();
        run.delivery_sql.clear();
        create_run_with_tasks_conn(&mut conn, &run, &[dummy_task("t1", "backend", vec![])])
            .unwrap();

        let phase1_sql = "CREATE TABLE sys_order (id BIGINT PRIMARY KEY, status VARCHAR(32));";
        update_run_delivery_conn(
            &conn,
            "r1",
            "completed",
            "completed",
            phase1_sql,
            "一期交付",
        )
        .unwrap();
        let r1 = load_run_conn(&conn, "r1").unwrap().unwrap();
        assert_eq!(r1.delivery_sql, phase1_sql);

        // 相同 SQL 或子串不重复追加
        update_run_delivery_conn(
            &conn,
            "r1",
            "completed",
            "completed",
            phase1_sql,
            "重复汇总",
        )
        .unwrap();
        let r1_dup = load_run_conn(&conn, "r1").unwrap().unwrap();
        assert_eq!(r1_dup.delivery_sql, phase1_sql);

        // 二期未提供新 SQL 时保留一期建表脚本
        update_run_delivery_conn(&conn, "r1", "completed", "completed", "", "仅改前端").unwrap();
        let r1_empty = load_run_conn(&conn, "r1").unwrap().unwrap();
        assert_eq!(r1_empty.delivery_sql, phase1_sql);

        // 二期增量改造 SQL 以分段注释追加在末尾，保留一期建表脚本
        let phase2_sql = "ALTER TABLE sys_order ADD COLUMN export_batch_id VARCHAR(64);";
        update_run_delivery_conn(
            &conn,
            "r1",
            "completed",
            "completed",
            phase2_sql,
            "二期交付",
        )
        .unwrap();
        let r2 = load_run_conn(&conn, "r1").unwrap().unwrap();
        assert!(r2.delivery_sql.starts_with(phase1_sql));
        assert!(r2.delivery_sql.contains("-- === 增量改造 SQL（"));
        assert!(r2.delivery_sql.ends_with(phase2_sql));
    }

    #[test]
    fn multi_round_snapshot_round_touched_files_and_segmented_delivery_sql() {
        let mut conn = setup_mem_team_db();
        let mut run = persistence_run();
        run.status = "completed".into();
        run.stage = "completed".into();
        run.delivery_sql = "CREATE TABLE sys_notice (id BIGINT PRIMARY KEY);".into();
        run.synthesis_report = "第 1 期交付总结".into();

        let mut be = dummy_task("t-be", "backend", vec![]);
        be.project_name = "tsm-server".into();
        be.status = "completed".into();
        be.touched_files = vec!["NoticeController.java".into()];
        be.round_touched_files = vec!["NoticeController.java".into()];

        let mut fe = dummy_task("t-fe", "frontend", vec![]);
        fe.project_name = "tsm-ui".into();
        fe.status = "completed".into();
        fe.touched_files = vec!["NoticeList.vue".into()];
        fe.round_touched_files = vec!["NoticeList.vue".into()];

        create_run_with_tasks_conn(&mut conn, &run, &[be, fe]).unwrap();
        upsert_contract_conn(
            &conn,
            "r1",
            "t-be",
            "backend",
            "Notice API v1",
            "GET /api/notice",
            "",
        )
        .unwrap();

        // 历史已完成单未写 team_rounds 时保持兼容（rounds 为空，currentRoundNo = 1）
        let legacy_detail = load_run_detail_conn(&conn, "r1", 0).unwrap().unwrap();
        assert!(legacy_detail.rounds.is_empty());
        assert_eq!(legacy_detail.run.current_round_no, 1);

        // 发起第 2 期改造（仅选中后端，前端不参与），应先快照第 1 期再递增至第 2 期并清零后端 round_touched_files
        schedule_revision_conn(
            &mut conn,
            "r1",
            &[RevisionTaskTarget {
                task_id: "t-be".into(),
                note: "给公告表增加置顶字段并支持排序".into(),
                images: vec![],
                replace_images: false,
                extra_depends_on: vec![],
            }],
            Some("GET /api/notice 新增 isTop 字段"),
            None,
            true,
            &RevisionRoundOptions {
                round_requirement: Some("二期：公告支持置顶与按置顶排序".into()),
                round_title: Some("公告置顶迭代".into()),
                requires_sql: Some(true),
                sql_note: Some(
                    "```sql\nALTER TABLE sys_notice ADD COLUMN is_top INT DEFAULT 0;\n```".into(),
                ),
                ..Default::default()
            },
        )
        .unwrap();

        let mid = load_run_detail_conn(&conn, "r1", 0).unwrap().unwrap();
        assert_eq!(mid.run.current_round_no, 2);
        assert_eq!(mid.rounds.len(), 2);
        assert_eq!(mid.rounds[0].round_no, 1);
        assert_eq!(mid.rounds[0].status, "completed");
        assert!(mid.rounds[0].tasks.iter().all(|t| t.participated));
        assert_eq!(
            mid.rounds[0].delivery_sql,
            "CREATE TABLE sys_notice (id BIGINT PRIMARY KEY);"
        );
        assert_eq!(mid.rounds[1].round_no, 2);
        assert_eq!(mid.rounds[1].status, "running");
        assert_eq!(mid.rounds[1].title, "公告置顶迭代");
        assert!(mid.rounds[1].requires_db);

        let be_mid = mid.tasks.iter().find(|t| t.id == "t-be").unwrap();
        assert_eq!(
            be_mid.touched_files,
            vec!["NoticeController.java".to_string()]
        );
        assert!(be_mid.round_touched_files.is_empty());

        // 模拟第 2 期后端执行并完成
        let (_, att) =
            claim_task_attempt_conn(&conn, "t-be", "sess-be", "hash", "running").unwrap();
        assert!(finish_task_fenced_conn(
            &conn,
            "t-be",
            &att,
            "completed",
            "已完成置顶字段开发",
            None,
            "passed",
            "ok",
            0,
            &["NoticeController.java".into(), "NoticeMapper.xml".into()],
            &["NoticeMapper.xml".into()],
        )
        .unwrap());

        let after_tasks = super::store::load_tasks_for_run_conn(&conn, "r1").unwrap();
        let r2_snaps = vec![
            build_round_task_snapshot(
                &after_tasks[0],
                true,
                "给公告表增加置顶字段并支持排序",
                false,
            ),
            build_round_task_snapshot(&after_tasks[1], false, "", false),
        ];
        let r2 = TeamRound {
            round_no: 2,
            title: "公告置顶迭代".into(),
            requirement: "二期：公告支持置顶与按置顶排序".into(),
            status: "completed".into(),
            stage: "completed".into(),
            requires_db: true,
            execution_plan: String::new(),
            sql_schema_draft: "ALTER TABLE sys_notice ADD COLUMN is_top INT DEFAULT 0;".into(),
            interface_spec: "GET /api/notice 新增 isTop 字段".into(),
            delivery_sql: "ALTER TABLE sys_notice ADD COLUMN is_top INT DEFAULT 0;".into(),
            rework_sql_patches: vec![],
            synthesis_report: "第 2 期交付完成".into(),
            tasks: r2_snaps,
            contracts: vec![],
            created_at: "2026-11-25 10:00:00".into(),
            finished_at: "2026-11-25 10:05:00".into(),
        };
        finalize_round_delivery_conn(&conn, "r1", "completed", "completed", &r2).unwrap();

        let done = load_run_detail_conn(&conn, "r1", 0).unwrap().unwrap();
        assert_eq!(done.rounds.len(), 2);
        assert_eq!(
            done.rounds[1].delivery_sql,
            "ALTER TABLE sys_notice ADD COLUMN is_top INT DEFAULT 0;"
        );
        let r2_be = done.rounds[1]
            .tasks
            .iter()
            .find(|t| t.id == "t-be")
            .unwrap();
        let r2_fe = done.rounds[1]
            .tasks
            .iter()
            .find(|t| t.id == "t-fe")
            .unwrap();
        assert!(r2_be.participated);
        assert_eq!(r2_be.touched_files, vec!["NoticeMapper.xml".to_string()]);
        assert!(!r2_fe.participated);
        assert!(r2_fe.touched_files.is_empty());

        // run.delivery_sql 按期号分段汇总
        assert!(done.run.delivery_sql.contains("-- === 第 1 期"));
        assert!(done.run.delivery_sql.contains("CREATE TABLE sys_notice"));
        assert!(done
            .run
            .delivery_sql
            .contains("-- === 第 2 期 · 公告置顶迭代 SQL ==="));
        assert!(done
            .run
            .delivery_sql
            .contains("ALTER TABLE sys_notice ADD COLUMN is_top"));

        // 校验 JSON camelCase 协议字段严格对齐
        let v = serde_json::to_value(&done).unwrap();
        assert_eq!(v["run"]["currentRoundNo"], 2);
        assert_eq!(v["run"]["leadAgentId"], "none");
        assert_eq!(v["rounds"][1]["roundNo"], 2);
        assert_eq!(v["rounds"][1]["requiresDb"], true);
        assert_eq!(v["rounds"][1]["tasks"][0]["projectName"], "tsm-server");
        assert_eq!(v["rounds"][1]["tasks"][0]["participated"], true);
        assert_eq!(v["rounds"][1]["tasks"][1]["participated"], false);
    }

    #[test]
    fn extract_delivery_sql_keeps_contract_sql_even_when_draft_exists() {
        let mut run = persistence_run();
        run.sql_schema_draft = "```sql\nCREATE TABLE sys_base (id BIGINT PRIMARY KEY);\n```".into();
        let contracts = vec![
            TeamContract {
                id: "c1".into(),
                run_id: "r1".into(),
                from_task_id: "t-sql".into(),
                domain: "sql".into(),
                title: "Extra Index".into(),
                schema_or_api: "CREATE INDEX idx_base_id ON sys_base(id);".into(),
                notes: String::new(),
                created_at: "2026-11-25 10:00:00".into(),
            },
            TeamContract {
                id: "c2".into(),
                run_id: "r1".into(),
                from_task_id: "t-be".into(),
                domain: "backend".into(),
                title: "Backend DDL".into(),
                schema_or_api:
                    "API /api/base\n```sql\nALTER TABLE sys_base ADD COLUMN code VARCHAR(32);\n```"
                        .into(),
                notes: String::new(),
                created_at: "2026-11-25 10:01:00".into(),
            },
        ];
        let merged = super::runner::extract_delivery_sql(&run, &contracts);
        assert!(merged.contains("CREATE TABLE sys_base"));
        assert!(merged.contains("CREATE INDEX idx_base_id"));
        assert!(merged.contains("ALTER TABLE sys_base ADD COLUMN code"));
    }

    #[test]
    fn lead_agent_config_run_persistence_and_v6_migration() {
        use super::store::*;
        let mut conn = setup_mem_team_db();
        let mut cfg = super::types::TeamGlobalConfig::default();
        assert_eq!(cfg.default_lead_agent_id, "none");
        cfg.default_lead_agent_id = "whale-lead".into();
        save_config_conn(&conn, &cfg).unwrap();
        let loaded_cfg = load_config_conn(&conn);
        assert_eq!(loaded_cfg.default_lead_agent_id, "whale-lead");
        assert_eq!(
            serde_json::to_value(&loaded_cfg).unwrap()["defaultLeadAgentId"],
            "whale-lead"
        );

        let mut run = persistence_run();
        run.lead_agent_id = "whale-lead".into();
        create_run_with_tasks_conn(&mut conn, &run, &[dummy_task("t1", "backend", vec![])])
            .unwrap();
        assert_eq!(
            load_run_conn(&conn, "r1").unwrap().unwrap().lead_agent_id,
            "whale-lead"
        );

        update_run_lead_agent_conn(&conn, "r1", "arch-lead").unwrap();
        assert_eq!(
            load_run_conn(&conn, "r1").unwrap().unwrap().lead_agent_id,
            "arch-lead"
        );

        // 校验 v5 -> v6 迁移幂等且不丢数据
        conn.execute_batch(
            "DROP TABLE team_rounds;
             ALTER TABLE team_runs DROP COLUMN current_round_no;
             ALTER TABLE team_runs DROP COLUMN lead_agent_id;
             ALTER TABLE team_tasks DROP COLUMN round_touched_files_json;
             PRAGMA user_version = 5;",
        )
        .unwrap();
        super::schema::init_schema(&conn).unwrap();
        super::schema::init_schema(&conn).unwrap();
        let migrated = load_run_detail_conn(&conn, "r1", 0).unwrap().unwrap();
        assert_eq!(migrated.run.current_round_no, 1);
        assert_eq!(migrated.run.lead_agent_id, "none");
        assert!(migrated.rounds.is_empty());
        assert!(migrated.tasks[0].round_touched_files.is_empty());
    }

    #[test]
    fn revision_plan_requires_sql_heuristic_and_camel_case() {
        assert!(super::planner::revision_implies_sql(
            "给公告表新增置顶字段并加索引"
        ));
        assert!(!super::planner::revision_implies_sql(
            "调整弹窗按钮颜色和间距"
        ));
        let res = super::planner::RevisionPlanResult {
            cascading: true,
            summary: "需要改表与接口联动".into(),
            analysis: String::new(),
            interface_spec_addition: String::new(),
            requires_sql: true,
            members: vec![],
            new_members: vec![],
        };
        assert_eq!(serde_json::to_value(&res).unwrap()["requiresSql"], true);
    }

    #[test]
    fn ask_peer_resolves_project_name_teammates_line_and_scans_cjk_and_extra_exts() {
        let mut be = dummy_task("tsk-be", "backend", vec![]);
        be.project_name = "tsm-server".into();
        let mut fe1 = dummy_task("tsk-fe1", "frontend", vec![]);
        fe1.project_name = "tsm-ui".into();
        let mut fe2 = dummy_task("tsk-fe2", "frontend", vec![]);
        fe2.project_name = "观民宗前端".into();
        let tasks = vec![be, fe1, fe2];

        // 多个前端时按 project_name 精准/模糊定位
        assert_eq!(
            super::tools::resolve_peer_task(&tasks, "tsk-be", "TSM-UI").map(|t| t.id.as_str()),
            Some("tsk-fe1")
        );
        assert_eq!(
            super::tools::resolve_peer_task(&tasks, "tsk-be", "观民宗").map(|t| t.id.as_str()),
            Some("tsk-fe2")
        );
        assert_eq!(
            super::tools::resolve_peer_task(&tasks, "tsk-fe1", "tsk-fe2").map(|t| t.id.as_str()),
            Some("tsk-fe2")
        );
        assert_eq!(
            super::tools::resolve_peer_task(&tasks, "tsk-fe1", "backend").map(|t| t.id.as_str()),
            Some("tsk-be")
        );

        let roster = super::prompts::format_teammates_line(&tasks, "tsk-be");
        assert!(roster.contains("tsk-fe1 | tsm-ui | frontend"));
        assert!(roster.contains("tsk-fe2 | 观民宗前端 | frontend"));
        assert!(!roster.contains("tsk-be"));

        // 中文关键词提取 + 扩展后缀扫描（MyBatis .xml、.wxml、.properties）
        let kws = super::tools::extract_peer_search_keywords(
            "观民宗",
            "sys_notice表的公告状态字段在Mapper里叫什么",
        );
        assert!(kws.iter().any(|k| k == "观民宗"));
        assert!(kws.iter().any(|k| k == "sys_notice"));
        assert!(kws.iter().any(|k| k.contains("公告状态")));

        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("NoticeMapper.xml"),
            "<mapper><select id=\"list\">SELECT 公告状态 FROM sys_notice</select></mapper>",
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("notice.wxml"),
            "<view class=\"title\">观民宗公告</view>",
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("application.properties"),
            "app.notice.title=观民宗系统\n",
        )
        .unwrap();
        let evidence = super::tools::scan_peer_repo_evidence(
            tmp.path(),
            "观民宗",
            "公告状态字段在Mapper里怎么查",
        );
        assert!(evidence.contains("NoticeMapper.xml"));
        assert!(evidence.contains("notice.wxml"));
        assert!(evidence.contains("application.properties"));
    }

    #[test]
    fn qa_tool_access_blocks_file_writes_but_allows_verification_commands() {
        use super::tools::team_qa_verify_tool;
        for allowed in [
            "read",
            "grep",
            "glob",
            "code_explore",
            "team_ask_peer",
            "memory_recall",
            "run_command",
            "todo_write",
        ] {
            assert!(
                team_qa_verify_tool(allowed),
                "expected QA tool `{allowed}` to be allowed"
            );
        }
        for denied in [
            "edit",
            "write",
            "write_file",
            "edit_file",
            "create_file",
            "team_publish_contract",
            "task",
        ] {
            assert!(
                !team_qa_verify_tool(denied),
                "expected QA tool `{denied}` to be denied"
            );
        }
    }

    #[test]
    fn qa_upstream_defect_routing_resets_only_responsible_specialists_and_preserves_sessions() {
        use super::prompts::{
            collect_upstream_ancestor_tasks, format_qa_upstream_roster, is_pipeline_qa_gate_task,
        };
        use super::runner::{resolve_qa_rework_targets, VerifierReworkTarget, VerifierVerdict};
        use super::store::{
            load_task_conn, promote_retest_ancestors_passed_conn, route_qa_rework_fenced_conn,
        };

        let mut conn = setup_mem_team_db();
        let run = persistence_run();

        let mut be = dummy_task("tsk_100_61d0c", "backend", vec![]);
        be.project_name = "tsm-server".into();
        be.working_dir = "D:/MZ/tsm-server".into();
        be.status = "completed".into();
        be.session_id = "sess_be_native".into();
        be.verify_verdict = "passed".into();
        be.touched_files = vec!["ReligionGroupVo.java".into()];

        let mut fe = dummy_task("tsk_100_97391", "frontend", vec![]);
        fe.project_name = "tsm-ui".into();
        fe.working_dir = "D:/MZ/tsm-ui".into();
        fe.status = "completed".into();
        fe.session_id = "sess_fe_native".into();
        fe.verify_verdict = "passed".into();
        fe.touched_files = vec!["src/utils/tsm.js".into()];

        let mut mob = dummy_task("tsk_100_mob01", "mobile", vec![]);
        mob.project_name = "tsm-mini".into();
        mob.working_dir = "D:/MZ/tsm-mini".into();
        mob.status = "completed".into();
        mob.session_id = "sess_mob_native".into();
        mob.verify_verdict = "passed".into();

        let mut qa = dummy_task(
            "tsk_200_bc69f",
            "qa",
            vec!["tsk_100_61d0c", "tsk_100_97391", "tsk_100_mob01"],
        );
        qa.title = "宗教团体负责人法名道名展示与导出回归验收".into();

        let tasks = vec![be.clone(), fe.clone(), mob.clone(), qa.clone()];
        create_run_with_tasks_conn(&mut conn, &run, &tasks).unwrap();
        assert!(is_pipeline_qa_gate_task("pipeline", &qa));
        assert!(!is_pipeline_qa_gate_task("triage", &qa));
        assert!(!is_pipeline_qa_gate_task("pipeline", &be));

        let ancestors = collect_upstream_ancestor_tasks(&tasks, &qa);
        assert_eq!(ancestors.len(), 3);
        let roster = format_qa_upstream_roster(&ancestors);
        assert!(roster.contains("tsk_100_61d0c"));
        assert!(roster.contains("D:/MZ/tsm-ui"));

        // 解析 Verifier 返回的 rework_targets：支持精确 ID、短后缀 #97391、自动忽略 QA 自身与非法目标并去重合并
        let verdict = VerifierVerdict {
            passed: false,
            summary: "发现前端 P1 阻断缺陷与后端 P2 脱敏一致性缺陷".into(),
            repair_instructions: String::new(),
            rework_targets: vec![
                VerifierReworkTarget {
                    task_id: "#97391".into(),
                    instructions: "修复 tsm.js formatLeaderWithTitle 姓名与法名一致去重逻辑".into(),
                },
                VerifierReworkTarget {
                    task_id: "tsk_100_61d0c".into(),
                    instructions: "补齐 ReligionGroupVo leaderReligiousTitle 脱敏注解".into(),
                },
                VerifierReworkTarget {
                    task_id: "tsk_200_bc69f".into(),
                    instructions: "不应该打回 QA 自己".into(),
                },
            ],
        };
        let resolved = resolve_qa_rework_targets(&verdict, &ancestors, "QA 验收结论：不通过");
        assert_eq!(resolved.len(), 2);
        assert_eq!(resolved[0].task_id, "tsk_100_97391");
        assert_eq!(resolved[1].task_id, "tsk_100_61d0c");

        let (_, qa_attempt_id) =
            claim_task_attempt_conn(&conn, &qa.id, "sess_qa", "hqa", "running").unwrap();

        // 过期 attempt_id 栅栏必须拒绝写回
        let stale = route_qa_rework_fenced_conn(
            &mut conn,
            &run.id,
            &qa.id,
            "wrong_attempt",
            1,
            2,
            "QA 报告",
            &verdict.summary,
            &[],
            &[],
            &resolved,
        )
        .unwrap();
        assert!(!stale);

        // 有效 attempt_id 成功回流：仅命中的前后端进入 repairing/qa_rework 且保留原会话；未命中的 mobile 保持 completed；QA 回到 pending/routed_rework
        let ok = route_qa_rework_fenced_conn(
            &mut conn,
            &run.id,
            &qa.id,
            &qa_attempt_id,
            1,
            2,
            "QA 报告正文",
            &verdict.summary,
            &[],
            &[],
            &resolved,
        )
        .unwrap();
        assert!(ok);

        let be_after = load_task_conn(&conn, &be.id).unwrap().unwrap();
        assert_eq!(be_after.status, "repairing");
        assert_eq!(be_after.verify_verdict, "qa_rework");
        assert_eq!(be_after.repair_count, 1);
        assert_eq!(be_after.session_id, "sess_be_native");
        assert!(be_after.revision_note.contains("ReligionGroupVo"));

        let fe_after = load_task_conn(&conn, &fe.id).unwrap().unwrap();
        assert_eq!(fe_after.status, "repairing");
        assert_eq!(fe_after.verify_verdict, "qa_rework");
        assert_eq!(fe_after.repair_count, 1);
        assert_eq!(fe_after.session_id, "sess_fe_native");
        assert!(fe_after.revision_note.contains("formatLeaderWithTitle"));

        let mob_after = load_task_conn(&conn, &mob.id).unwrap().unwrap();
        assert_eq!(mob_after.status, "completed");
        assert_eq!(mob_after.verify_verdict, "passed");
        assert_eq!(mob_after.repair_count, 0);

        let qa_after = load_task_conn(&conn, &qa.id).unwrap().unwrap();
        assert_eq!(qa_after.status, "pending");
        assert_eq!(qa_after.verify_verdict, "routed_rework");
        assert_eq!(qa_after.repair_count, 1);
        assert!(qa_after.verify_feedback.contains("#97391"));
        assert!(qa_after.verify_feedback.contains("#61d0c"));

        let detail = load_run_detail_conn(&conn, &run.id, 0).unwrap().unwrap();
        assert!(
            detail
                .events
                .iter()
                .filter(|e| e.kind == "task_qa_rework_routed")
                .count()
                >= 3
        );

        // 模拟前后端返工完成（进入 retest 态），随后 QA 复测通过并统一将上游 retest 升级为 passed
        let (_, be_att2) =
            claim_task_attempt_conn(&conn, &be.id, "sess_be_native", "hbe", "repairing").unwrap();
        finish_task_fenced_conn(
            &conn,
            &be.id,
            &be_att2,
            "completed",
            "已补齐脱敏注解",
            None,
            "retest",
            "等待复测",
            1,
            &["ReligionGroupVo.java".into()],
            &["ReligionGroupVo.java".into()],
        )
        .unwrap();
        let (_, fe_att2) =
            claim_task_attempt_conn(&conn, &fe.id, "sess_fe_native", "hfe", "repairing").unwrap();
        finish_task_fenced_conn(
            &conn,
            &fe.id,
            &fe_att2,
            "completed",
            "已修复去重逻辑",
            None,
            "retest",
            "等待复测",
            1,
            &["src/utils/tsm.js".into()],
            &["src/utils/tsm.js".into()],
        )
        .unwrap();

        let promoted = promote_retest_ancestors_passed_conn(
            &conn,
            &run.id,
            &[be.id.clone(), fe.id.clone(), mob.id.clone()],
            "二轮回归全部通过",
        )
        .unwrap();
        assert_eq!(promoted, 2);
        assert_eq!(
            load_task_conn(&conn, &be.id)
                .unwrap()
                .unwrap()
                .verify_verdict,
            "passed"
        );
        assert_eq!(
            load_task_conn(&conn, &fe.id)
                .unwrap()
                .unwrap()
                .verify_verdict,
            "passed"
        );
    }

    #[test]
    fn in_place_rework_keeps_current_round_no_and_preserves_round_touched_files() {
        use super::store::{load_round_conn, load_task_conn};

        let mut conn = setup_mem_team_db();
        let mut run = persistence_run();
        run.status = "completed".into();
        run.stage = "completed".into();
        run.current_round_no = 2;

        let mut be = dummy_task("t_be", "backend", vec![]);
        be.status = "completed".into();
        be.session_id = "sess_be".into();
        be.touched_files = vec!["A.java".into(), "B.java".into()];
        be.round_touched_files = vec!["B.java".into()];

        let mut fe = dummy_task("t_fe", "frontend", vec![]);
        fe.status = "completed".into();
        fe.session_id = "sess_fe".into();
        fe.touched_files = vec!["page.vue".into()];
        fe.round_touched_files = vec!["page.vue".into()];

        create_run_with_tasks_conn(&mut conn, &run, &[be.clone(), fe.clone()]).unwrap();
        // 先落盘第 2 期已完成快照
        let r2_snap = TeamRound {
            round_no: 2,
            title: "第 2 期 · 追加需求".into(),
            requirement: "增加维护结束时间与 5 秒倒计时".into(),
            status: "completed".into(),
            stage: "completed".into(),
            requires_db: false,
            execution_plan: String::new(),
            sql_schema_draft: String::new(),
            interface_spec: String::new(),
            delivery_sql: "ALTER TABLE sys_announcement ADD maintenance_end_time TIMESTAMP;".into(),
            rework_sql_patches: vec![],
            synthesis_report: "第 2 期首版交付总结".into(),
            tasks: vec![
                build_round_task_snapshot(&be, true, "后端支持维护结束时间", false),
                build_round_task_snapshot(&fe, true, "前端增加 5 秒倒计时", false),
            ],
            contracts: vec![],
            created_at: "2026-11-25 10:00:00".into(),
            finished_at: "2026-11-25 10:30:00".into(),
        };
        finalize_round_delivery_conn(&conn, &run.id, "completed", "completed", &r2_snap).unwrap();

        // 在第 2 期已交付状态下触发原地返工（in_place_rework = true）：不应升为第 3 期，且应保留第 2 期已改文件与原标题/需求
        schedule_revision_conn(
            &mut conn,
            &run.id,
            &[RevisionTaskTarget {
                task_id: fe.id.clone(),
                note: "修复 5 秒倒计时未结束时按钮仍可点击的 bug".into(),
                images: vec![],
                replace_images: false,
                extra_depends_on: vec![],
            }],
            None,
            None,
            true,
            &RevisionRoundOptions {
                round_requirement: Some("修复第 2 期倒计时按钮禁用逻辑".into()),
                round_title: None,
                requires_sql: Some(false),
                sql_note: None,
                in_place_rework: true,
                ..Default::default()
            },
        )
        .unwrap();

        let run_after = load_run_conn(&conn, &run.id).unwrap().unwrap();
        assert_eq!(run_after.current_round_no, 2);
        assert_eq!(run_after.status, "running");

        let fe_after = load_task_conn(&conn, &fe.id).unwrap().unwrap();
        assert_eq!(fe_after.status, "pending");
        assert_eq!(fe_after.session_id, "sess_fe");
        assert_eq!(fe_after.round_touched_files, vec!["page.vue".to_string()]);
        assert!(fe_after.revision_note.contains("倒计时"));

        let be_after = load_task_conn(&conn, &be.id).unwrap().unwrap();
        assert_eq!(be_after.status, "completed");

        let round2 = load_round_conn(&conn, &run.id, 2).unwrap().unwrap();
        assert_eq!(round2.title, "第 2 期 · 追加需求");
        assert!(round2.requirement.contains("增加维护结束时间与 5 秒倒计时"));
        assert!(round2.requirement.contains("修复第 2 期倒计时按钮禁用逻辑"));
        assert!(load_round_conn(&conn, &run.id, 3).unwrap().is_none());
    }

    #[tokio::test]
    async fn team_qa_and_readonly_deny_write_with_error_tool_result_instead_of_stripping() {
        use super::tools::{
            apply_session_team_tools, register_team_session_ctx, unregister_team_session_ctx,
            ActiveTeamSessionCtx, TeamToolAccessMiddleware, TeamToolAccessMode,
        };
        use futures::stream::{self, BoxStream};
        use futures::StreamExt;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};
        use zap_capabilities::tools::WriteFileTool;
        use zap_kernel::agent::Agent;
        use zap_kernel::event::{AgentCommand, AgentEvent, StopReason};
        use zap_kernel::message::{Message, Role};
        use zap_kernel::middleware::ToolMiddleware;
        use zap_kernel::provider::{ChatOptions, LlmProvider};
        use zap_kernel::request::RequestCtx;
        use zap_kernel::stream::{ProviderError, StreamEvent};
        use zap_kernel::tool::{Tool, ToolCall, ToolDef, ToolRegistry};

        // 1) apply_session_team_tools 必须通过 tool_allowlist + extra_middlewares 拦截，
        // 绝不再挂会静默剥离 tool_calls 的 extra_hooks。
        let sid_qa = format!("test-qa-{}", uuid::Uuid::new_v4().simple());
        register_team_session_ctx(
            &sid_qa,
            ActiveTeamSessionCtx {
                run_id: "r1".into(),
                task_id: "t1".into(),
                domain: "qa".into(),
                actor_label: "QA".into(),
                provider_name: String::new(),
                access_mode: TeamToolAccessMode::QaVerifyOnly,
            },
        );
        let cfg = zap_config::config::Config::default();
        let tmp = tempfile::tempdir().unwrap();
        let mut rt_qa =
            zap_coding::CodingRuntimeConfig::from_config(&cfg, tmp.path(), None, None, true, false);
        apply_session_team_tools(&mut rt_qa, Some(&sid_qa));
        unregister_team_session_ctx(&sid_qa);

        assert!(
            rt_qa.extra_hooks.is_empty(),
            "QA mode must not attach on_model_response hooks that strip tool_calls"
        );
        assert_eq!(rt_qa.extra_middlewares.len(), 1);
        let qa_allow = rt_qa.tool_allowlist.as_ref().expect("QA allowlist set");
        assert!(qa_allow.iter().any(|t| t == "run_command"));
        assert!(qa_allow.iter().any(|t| t == "read"));
        assert!(!qa_allow.iter().any(|t| t == "write"));
        assert!(!qa_allow.iter().any(|t| t == "edit"));

        let sid_ro = format!("test-ro-{}", uuid::Uuid::new_v4().simple());
        register_team_session_ctx(
            &sid_ro,
            ActiveTeamSessionCtx {
                run_id: "r1".into(),
                task_id: "t2".into(),
                domain: "backend".into(),
                actor_label: "BE".into(),
                provider_name: String::new(),
                access_mode: TeamToolAccessMode::ReadOnly,
            },
        );
        let mut rt_ro =
            zap_coding::CodingRuntimeConfig::from_config(&cfg, tmp.path(), None, None, true, false);
        apply_session_team_tools(&mut rt_ro, Some(&sid_ro));
        unregister_team_session_ctx(&sid_ro);

        assert!(
            rt_ro.extra_hooks.is_empty(),
            "ReadOnly mode must not attach on_model_response hooks that strip tool_calls"
        );
        assert_eq!(rt_ro.extra_middlewares.len(), 1);
        let ro_allow = rt_ro
            .tool_allowlist
            .as_ref()
            .expect("ReadOnly allowlist set");
        assert!(ro_allow.iter().any(|t| t == "read"));
        assert!(!ro_allow.iter().any(|t| t == "write"));
        assert!(!ro_allow.iter().any(|t| t == "run_command"));

        // 2) 中间件直接按规范名拦截 `write` 及其别名 `write_file`（如写 AppData/Local/Temp）。
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let req_ctx = RequestCtx::new(tx, None);
        let write_tool: Arc<dyn Tool> = Arc::new(WriteFileTool);
        let qa_mw = TeamToolAccessMiddleware::new(TeamToolAccessMode::QaVerifyOnly);
        let mut alias_call = ToolCall {
            id: "c_alias".into(),
            name: "write_file".into(),
            arguments: r#"{"path":"C:/Users/demo/AppData/Local/Temp/qa.py","content":"print(1)"}"#
                .into(),
        };
        let outcome = qa_mw.before(&mut alias_call, &write_tool, &req_ctx).await;
        assert!(outcome.is_deny());
        assert!(
            outcome
                .deny_reason()
                .is_some_and(|r| r.contains("run_command")),
            "QA deny reason should guide model to run_command: {outcome:?}"
        );

        let ro_mw = TeamToolAccessMiddleware::new(TeamToolAccessMode::ReadOnly);
        let mut ro_call = ToolCall {
            id: "c_ro".into(),
            name: "write".into(),
            arguments: r#"{"path":"C:/Users/demo/AppData/Local/Temp/ro.txt","content":"x"}"#.into(),
        };
        let ro_outcome = ro_mw.before(&mut ro_call, &write_tool, &req_ctx).await;
        assert!(ro_outcome.is_deny());
        assert!(
            ro_outcome
                .deny_reason()
                .is_some_and(|r| r.contains("read-only")),
            "ReadOnly deny reason should guide model to read-only tools: {ro_outcome:?}"
        );

        // 3) 端到端内核 turn：即使模型在首轮空文本直接发 `write`，也不能静默剥离导致空回复 StopReason::Stopped，
        // 而是回传 is_error=true 的 ToolResult，让模型在第二轮改用验证命令/报告完成回合。
        struct QaRetryProvider {
            round: AtomicUsize,
            observed_tool_result: Arc<Mutex<Option<(String, String, bool)>>>,
        }

        #[async_trait::async_trait]
        impl LlmProvider for QaRetryProvider {
            fn model_name(&self) -> &str {
                "qa-mock"
            }

            async fn chat_stream(
                &self,
                messages: &[Message],
                _tools: &[ToolDef],
                _options: &ChatOptions,
            ) -> Result<BoxStream<'static, StreamEvent>, ProviderError> {
                let r = self.round.fetch_add(1, Ordering::SeqCst);
                if r == 0 {
                    Ok(stream::iter(vec![
                        StreamEvent::ToolCall(ToolCall {
                            id: "call_qa_write".into(),
                            name: "write".into(),
                            arguments:
                                r#"{"path":"C:/Users/demo/AppData/Local/Temp/check.py","content":"1"}"#
                                    .into(),
                        }),
                        StreamEvent::Done { truncated: false },
                    ])
                    .boxed())
                } else {
                    if let Some(tr) = messages.iter().rev().find(|m| m.role == Role::Tool) {
                        *self.observed_tool_result.lock().unwrap() = Some((
                            tr.tool_call_id.clone().unwrap_or_default(),
                            tr.text.clone(),
                            tr.is_error,
                        ));
                    }
                    Ok(stream::iter(vec![
                        StreamEvent::TextDelta("QA verified via run_command".into()),
                        StreamEvent::Done { truncated: false },
                    ])
                    .boxed())
                }
            }
        }

        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(WriteFileTool));
        let observed = Arc::new(Mutex::new(None));
        let provider = Arc::new(QaRetryProvider {
            round: AtomicUsize::new(0),
            observed_tool_result: Arc::clone(&observed),
        });
        let agent = Agent::builder()
            .provider(provider)
            .tools(reg.mount(&["write"]))
            .middleware(Arc::new(TeamToolAccessMiddleware::new(
                TeamToolAccessMode::QaVerifyOnly,
            )))
            .build();
        let mut handle = agent.spawn();
        handle
            .commands
            .send(AgentCommand::SendMessage {
                text: "run qa verification".into(),
                images: vec![],
            })
            .unwrap();

        let mut final_text = String::new();
        let mut emitted_results = Vec::new();
        let mut stop_reason = None;
        while let Some(ev) = handle.events.recv().await {
            match ev {
                AgentEvent::TextDelta(t) => final_text.push_str(&t),
                AgentEvent::ToolResult { result } => emitted_results.push(result),
                AgentEvent::TurnComplete { reason } => {
                    stop_reason = Some(reason);
                    break;
                }
                _ => {}
            }
        }
        handle.commands.send(AgentCommand::Shutdown).unwrap();
        let _ = handle.task.await;

        assert_eq!(stop_reason, Some(StopReason::Stopped));
        assert_eq!(final_text, "QA verified via run_command");
        assert_eq!(emitted_results.len(), 1);
        assert_eq!(emitted_results[0].call_id, "call_qa_write");
        assert!(emitted_results[0].is_error);
        assert!(emitted_results[0].content.contains("run_command"));

        let seen = observed.lock().unwrap().clone();
        assert!(
            seen.as_ref().is_some_and(|(id, text, is_err)| {
                id == "call_qa_write" && *is_err && text.contains("blocked:")
            }),
            "model must receive explicit is_error=true tool_result instead of silent drop: {seen:?}"
        );
    }

    #[test]
    fn extract_latest_native_turn_outcome_reads_only_latest_real_user_turn() {
        use zap_kernel::message::{Message, Role, TURN_DIAGNOSTIC_ORIGIN};
        use zap_kernel::tool::ToolCall;

        fn mk_msg(role: Role, text: &str) -> Message {
            Message {
                id: None,
                created_at_ms: 0,
                role,
                text: text.to_string(),
                tool_calls: Vec::new(),
                tool_call_id: None,
                is_error: false,
                meta: None,
                synthetic: false,
                autonomous_turn: false,
                internal_origin: None,
                reasoning: None,
                reasoning_blocks: Vec::new(),
                images: Vec::new(),
                notice: None,
            }
        }

        let mut old_edit = mk_msg(Role::Assistant, "old turn text that must not leak");
        old_edit.tool_calls.push(ToolCall {
            id: "tc_old".into(),
            name: "edit".into(),
            arguments: r#"{"path":"src/Old.java"}"#.into(),
        });

        let mut new_edit = mk_msg(Role::Assistant, "");
        new_edit.tool_calls.push(ToolCall {
            id: "tc_new".into(),
            name: "write".into(),
            arguments: r#"{"path":"src\\ReportController.java"}"#.into(),
        });

        let mut diag = mk_msg(Role::Assistant, "diagnostic noise");
        diag.internal_origin = Some(TURN_DIAGNOSTIC_ORIGIN.to_string());

        let final_pass = mk_msg(Role::Assistant, "QA 最终验收结论：PASS（通过）");

        let messages = vec![
            mk_msg(Role::User, "full initial prompt"),
            old_edit,
            mk_msg(Role::User, "继续"),
            new_edit,
            diag,
            final_pass,
        ];

        let (text, files) = super::runner::extract_latest_native_turn_outcome(&messages);
        assert_eq!(text, "QA 最终验收结论：PASS（通过）");
        assert_eq!(files, vec!["src/ReportController.java".to_string()]);
    }

    #[test]
    fn retry_continue_prompt_is_concise_and_avoids_full_prompt_bloat() {
        let mut t = dummy_task("t_qa", "qa", vec!["t_be"]);
        t.title = "联调验证报表中心框架端到端流程与扩展性".into();

        let empty_p = super::runner::render_retry_continue_prompt(
            &t,
            true,
            "智能体未产生任何有效输出或代码变更\n请实际检查目标代码库",
        );
        assert!(empty_p.starts_with("继续。"));
        assert!(empty_p.contains("请勿重复"));
        assert!(empty_p.chars().count() < 260);

        let err_p = super::runner::render_retry_continue_prompt(
            &t,
            false,
            "缺少 /api/report/tree 权限注解",
        );
        assert!(err_p.starts_with("继续。"));
        assert!(err_p.contains("缺少 /api/report/tree 权限注解"));
        assert!(err_p.chars().count() < 300);
    }

    #[test]
    fn fresh_session_id_is_distinct_and_isolated() {
        let wd = std::path::Path::new("D:/Projects/Zap");
        let a = super::sessions::fresh_session_id_for_binding("team_r1_t1", wd).unwrap();
        let b = super::sessions::fresh_session_id_for_binding("team_r1_t1", wd).unwrap();
        assert_ne!(a, b);
        assert!(a.starts_with("team_r1_t1-"));
    }

    #[test]
    fn extract_round_delivery_sql_reads_touched_sql_files_and_revision_implies_report_sql() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join(format!(
                "test_sql_extract_{}",
                uuid::Uuid::new_v4().simple()
            ));
        let sql_sub = dir.join("sql");
        std::fs::create_dir_all(&sql_sub).unwrap();
        let f1 = sql_sub.join("01_ddl.sql");
        let f2 = sql_sub.join("02_init.sql");
        std::fs::write(&f1, "\u{feff}CREATE TABLE Sys_Report (ID INT);").unwrap();
        std::fs::write(&f2, "INSERT INTO Sys_Report VALUES (1);").unwrap();

        let mut t = dummy_task("t_be", "backend", vec![]);
        t.working_dir = dir.to_string_lossy().replace('\\', "/");
        t.round_touched_files = vec![
            "sql/02_init.sql".into(),
            "sql/01_ddl.sql".into(),
            "src/Main.java".into(),
        ];

        let out = super::runner::extract_round_delivery_sql("", &[], &[&t]);
        let _ = std::fs::remove_dir_all(&dir);

        assert!(out.contains("-- === 文件: sql/01_ddl.sql ==="));
        assert!(out.contains("CREATE TABLE Sys_Report (ID INT);"));
        assert!(out.contains("-- === 文件: sql/02_init.sql ==="));
        assert!(out.contains("INSERT INTO Sys_Report VALUES (1);"));
        assert!(
            out.find("01_ddl.sql").unwrap() < out.find("02_init.sql").unwrap(),
            "sql files should be sorted deterministically"
        );

        assert!(super::planner::revision_implies_sql(
            "新增一份员工花名册配置表初始化脚本"
        ));
        assert!(super::planner::revision_implies_sql(
            "把 02 报表脚本里的 IF/GO 去掉"
        ));
        assert!(!super::planner::revision_implies_sql(
            "调整前端报表页面按钮颜色和间距"
        ));
    }

    #[test]
    fn repo_conventions_verifier_slicing_contract_paths_and_clarifications_work() {
        use super::prompts::inspect_repo_conventions;
        use super::runner::{extract_api_paths_from_text, slice_meaningful_source_content};
        use super::store::{
            create_run_with_tasks_conn, load_run_detail_conn, update_run_draft_cas_conn,
            RunDraftExtras,
        };
        use super::types::{format_confirmed_clarifications, PlanClarificationItem};

        // 1. Repo convention probe captures stack, routes, wrappers, permissions & table style
        let repo = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join(format!("test_repo_conv_{}", uuid::Uuid::new_v4().simple()));
        let ctrl_dir = repo.join("src").join("controller");
        std::fs::create_dir_all(&ctrl_dir).unwrap();
        std::fs::write(
            repo.join("pom.xml"),
            "<project><dependencies><artifactId>spring-boot-starter-web</artifactId><artifactId>DmJdbcDriver18</artifactId><artifactId>mybatis-plus-boot-starter</artifactId></dependencies></project>",
        )
        .unwrap();
        std::fs::write(
            ctrl_dir.join("SysRoleController.java"),
            r#"package com.demo.controller;
import org.springframework.web.bind.annotation.*;
@RestController
@RequestMapping("/sys/role")
public class SysRoleController {
    @RequiresPermissions("system:role:export")
    @PostMapping("/export.do")
    public AjaxResult export() { return AjaxResult.success(); }
}
"#,
        )
        .unwrap();
        std::fs::write(
            ctrl_dir.join("SysRoleMapper.sql"),
            "CREATE TABLE SYS_ROLE_EXT (ID BIGINT PRIMARY KEY);",
        )
        .unwrap();

        let conv = inspect_repo_conventions(&repo);
        let _ = std::fs::remove_dir_all(&repo);
        assert!(conv.contains("SpringBoot"));
        assert!(conv.contains("DM8(Dameng)"));
        assert!(conv.contains("/sys/role"));
        assert!(conv.contains("AjaxResult"));
        assert!(conv.contains("system:role:export"));
        assert!(conv.contains("SYS_ROLE_EXT"));

        // 2. Verifier source slicer skips long import headers and preserves newly added tail methods
        let mut long_java = String::from("package com.demo;\n");
        for i in 0..80 {
            long_java.push_str(&format!("import com.demo.dep.UnusedDependencyClass{i};\n"));
        }
        long_java.push_str("public class BigService {\n");
        for i in 0..40 {
            long_java.push_str(&format!(
                "    public void legacyMethod{i}() {{ /* filler */ }}\n"
            ));
        }
        long_java.push_str("    public AjaxResult newlyAddedCountdownCheck(String endTime) { return AjaxResult.success(endTime); }\n}\n");

        let sliced = slice_meaningful_source_content(&long_java, 700);
        assert!(!sliced.contains("UnusedDependencyClass0"));
        assert!(sliced.contains("public class BigService"));
        assert!(sliced.contains("newlyAddedCountdownCheck"));

        // 3. API path extractor distinguishes REST endpoints from source file paths
        let paths = extract_api_paths_from_text(
            "POST `/sys/announcement/unreadList.do` and GET `/api/v2/roles/export`, touched `/src/SysRoleController.java`",
        );
        assert!(paths.contains(&"/sys/announcement/unreadList.do".to_string()));
        assert!(paths.contains(&"/api/v2/roles/export".to_string()));
        assert!(!paths.iter().any(|p| p.ends_with(".java")));

        // 4. Clarifications roundtrip through SQLite and format cleanly into confirmed decisions
        let mut conn = setup_mem_team_db();
        let mut r = persistence_run();
        r.clarifications = vec![PlanClarificationItem {
            id: "q1".into(),
            question: "倒计时 5 秒结束后如何处理？".into(),
            options: vec!["解锁关闭按钮由用户手动点击".into(), "自动关闭弹窗".into()],
            selected: "解锁关闭按钮由用户手动点击".into(),
            custom_note: String::new(),
        }];
        create_run_with_tasks_conn(&mut conn, &r, &[]).unwrap();
        let loaded = load_run_detail_conn(&conn, "r1", 0).unwrap().unwrap();
        assert_eq!(loaded.run.clarifications.len(), 1);
        assert_eq!(
            loaded.run.clarifications[0].selected,
            "解锁关闭按钮由用户手动点击"
        );

        let updated_clars = vec![PlanClarificationItem {
            id: "q1".into(),
            question: "倒计时 5 秒结束后如何处理？".into(),
            options: vec!["解锁关闭按钮由用户手动点击".into(), "自动关闭弹窗".into()],
            selected: "自动关闭弹窗".into(),
            custom_note: "右上角同步显示剩余秒数".into(),
        }];
        update_run_draft_cas_conn(
            &mut conn,
            "r1",
            Some(loaded.run.revision),
            "roundtrip",
            true,
            2,
            "",
            Some(true),
            &[],
            &RunDraftExtras {
                clarifications: Some(&updated_clars),
                ..Default::default()
            },
        )
        .unwrap();
        let reloaded = load_run_detail_conn(&conn, "r1", 0).unwrap().unwrap();
        let formatted = format_confirmed_clarifications(&reloaded.run.clarifications);
        assert!(formatted.contains("自动关闭弹窗 (右上角同步显示剩余秒数)"));
    }

    #[test]
    fn in_session_revision_prompt_is_concise_and_omits_full_baseline_spec() {
        use super::prompts::render_in_session_revision_prompt;

        let mut run = persistence_run();
        run.current_round_no = 3;
        run.interface_spec = "HUGE_LEGACY_INTERFACE_SPEC_SHOULD_NOT_REPEAT".into();
        run.sql_schema_draft = "CREATE TABLE HUGE_LEGACY_SQL_DRAFT (id INT);".into();

        let mut task = dummy_task("t_sql", "sql", vec![]);
        task.project_name = "SQL增量脚本".into();
        task.title = "数据库增量脚本".into();
        task.description = "HUGE_ROUND1_ORIGINAL_DESCRIPTION_SHOULD_NOT_REPEAT".into();
        task.revision_note = "把刚刚 DDL 语句表名前面加上 dbo.".into();

        let prompt = render_in_session_revision_prompt(&run, &task, true, &[], &[], true);
        assert!(prompt.contains("第 3 期返工修正"));
        assert!(prompt.contains("把刚刚 DDL 语句表名前面加上 dbo."));
        assert!(prompt.contains("team_publish_contract"));
        assert!(!prompt.contains("HUGE_LEGACY_INTERFACE_SPEC_SHOULD_NOT_REPEAT"));
        assert!(!prompt.contains("HUGE_LEGACY_SQL_DRAFT"));
        assert!(!prompt.contains("HUGE_ROUND1_ORIGINAL_DESCRIPTION_SHOULD_NOT_REPEAT"));
    }

    #[test]
    fn new_round_retires_sql_and_historical_round_sessions_while_in_place_rework_preserves_current()
    {
        use super::store::{load_round_conn, load_run_conn};

        let mut conn = setup_mem_team_db();
        let mut run = persistence_run();
        run.status = "completed".into();
        run.stage = "completed".into();
        run.current_round_no = 2;
        run.sql_session_id = "team_r1_sql_designer".into();

        let mut sql_task = dummy_task("t_sql", "sql", vec![]);
        sql_task.status = "completed".into();
        sql_task.session_id = "team_r1_t_sql_r2-hash-aaa".into();
        sql_task.project_hash = "0123456789abcdef".into();
        sql_task.attempt = 2;

        let mut be = dummy_task("t_be", "backend", vec!["t_sql".into()]);
        be.status = "completed".into();
        be.session_id = "team_r1_t_be_r2-hash-bbb".into();
        be.project_hash = "fedcba9876543210".into();
        be.attempt = 2;

        create_run_with_tasks_conn(&mut conn, &run, &[sql_task.clone(), be.clone()]).unwrap();

        // 存档一个残留旧 session_id 的第 1 期快照
        let mut r1_be = build_round_task_snapshot(&be, true, "一期后端", true);
        r1_be.session_id = "team_r1_t_be_r1-legacy".into();
        let r1 = TeamRound {
            round_no: 1,
            title: "第 1 期".into(),
            requirement: "初版".into(),
            status: "completed".into(),
            stage: "completed".into(),
            requires_db: true,
            execution_plan: String::new(),
            sql_schema_draft: String::new(),
            interface_spec: String::new(),
            delivery_sql: "CREATE TABLE t1 (id INT);".into(),
            rework_sql_patches: vec![],
            synthesis_report: "一期完成".into(),
            tasks: vec![r1_be],
            contracts: vec![],
            created_at: "2026-11-20 10:00:00".into(),
            finished_at: "2026-11-20 11:00:00".into(),
        };
        super::store::upsert_round_conn(&conn, &run.id, &r1).unwrap();

        // 1. 原地返工第 2 期：保留第 2 期活跃会话，同时清扫第 1 期残留旧会话
        let rework_out = schedule_revision_conn(
            &mut conn,
            &run.id,
            &[RevisionTaskTarget {
                task_id: "t_sql".into(),
                note: "给 DDL 补上 dbo. 前缀".into(),
                images: vec![],
                replace_images: false,
                extra_depends_on: vec![],
            }],
            None,
            None,
            true,
            &RevisionRoundOptions {
                in_place_rework: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!rework_out.starting_new_round);
        let rework_retired: Vec<&str> = rework_out
            .retired_sessions
            .iter()
            .map(|r| r.session_id.as_str())
            .collect();
        assert_eq!(rework_retired, vec!["team_r1_t_be_r1-legacy"]);
        let detail_rework = load_run_detail_conn(&conn, &run.id, 0).unwrap().unwrap();
        assert_eq!(
            detail_rework
                .tasks
                .iter()
                .find(|t| t.id == "t_sql")
                .unwrap()
                .session_id,
            "team_r1_t_sql_r2-hash-aaa"
        );
        assert_eq!(detail_rework.run.sql_session_id, "team_r1_sql_designer");

        // 模拟第 2 期返工完成后开启第 3 期
        super::store::set_run_status_conn(&conn, &run.id, "completed", Some("completed")).unwrap();
        let (_, att) = claim_task_attempt_conn(
            &conn,
            "t_sql",
            "team_r1_t_sql_r2-hash-aaa",
            "0123456789abcdef",
            "running",
        )
        .unwrap();
        assert!(finish_task_fenced_conn(
            &conn,
            "t_sql",
            &att,
            "completed",
            "已补 dbo",
            None,
            "passed",
            "ok",
            0,
            &[],
            &[],
        )
        .unwrap());

        // 2. 开启第 3 期：清空所有任务 session_id 与 sql_session_id，返回所有第 2 期及旧 SQL 设计会话待删除
        let r3_out = schedule_revision_conn(
            &mut conn,
            &run.id,
            &[RevisionTaskTarget {
                task_id: "t_be".into(),
                note: "三期新增统计导出".into(),
                images: vec![],
                replace_images: false,
                extra_depends_on: vec![],
            }],
            None,
            None,
            true,
            &RevisionRoundOptions {
                in_place_rework: false,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(r3_out.starting_new_round);
        assert_eq!(r3_out.next_round_no, 3);
        let r3_retired: Vec<&str> = r3_out
            .retired_sessions
            .iter()
            .map(|r| r.session_id.as_str())
            .collect();
        assert_eq!(
            r3_retired,
            vec![
                "team_r1_sql_designer",
                "team_r1_t_be_r2-hash-bbb",
                "team_r1_t_sql_r2-hash-aaa",
            ]
        );
        let run_r3 = load_run_conn(&conn, &run.id).unwrap().unwrap();
        assert!(run_r3.sql_session_id.is_empty());
        assert_eq!(run_r3.current_round_no, 3);
        let r2_snap = load_round_conn(&conn, &run.id, 2).unwrap().unwrap();
        assert!(r2_snap.tasks.iter().all(|t| t.session_id.is_empty()));
    }

    #[tokio::test]
    async fn sql_readonly_delivery_blocks_write_and_run_command_but_allows_publish_contract() {
        use std::sync::Arc;
        use zap_capabilities::tools::WriteFileTool;
        use zap_kernel::middleware::ToolMiddleware;
        use zap_kernel::request::RequestCtx;
        use zap_kernel::tool::{Tool, ToolCall};

        use super::tools::{
            apply_session_team_tools, register_team_session_ctx, unregister_team_session_ctx,
            ActiveTeamSessionCtx, TeamPublishContractTool, TeamToolAccessMiddleware,
            TeamToolAccessMode,
        };

        let tmp = tempfile::tempdir().expect("tempdir");
        let cfg = zap_config::config::Config::default();
        let sid_sql = format!("test-sql-panel-{}", uuid::Uuid::new_v4().simple());
        register_team_session_ctx(
            &sid_sql,
            ActiveTeamSessionCtx {
                run_id: "r1".into(),
                task_id: "t-sql".into(),
                domain: "sql".into(),
                actor_label: "SQL".into(),
                provider_name: String::new(),
                access_mode: TeamToolAccessMode::SqlReadOnlyDelivery,
            },
        );
        let mut rt_sql =
            zap_coding::CodingRuntimeConfig::from_config(&cfg, tmp.path(), None, None, true, false);
        apply_session_team_tools(&mut rt_sql, Some(&sid_sql));
        unregister_team_session_ctx(&sid_sql);

        let allow = rt_sql
            .tool_allowlist
            .as_ref()
            .expect("SqlReadOnlyDelivery allowlist set");
        assert!(allow.iter().any(|t| t == "read"));
        assert!(allow.iter().any(|t| t == "team_ask_peer"));
        assert!(allow.iter().any(|t| t == "team_publish_contract"));
        assert!(!allow.iter().any(|t| t == "write"));
        assert!(!allow.iter().any(|t| t == "edit"));
        assert!(!allow.iter().any(|t| t == "run_command"));
        assert!(rt_sql
            .extra_tools
            .iter()
            .any(|t| t.name() == "team_publish_contract"));

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let req_ctx = RequestCtx::new(tx, None);
        let mw = TeamToolAccessMiddleware::new(TeamToolAccessMode::SqlReadOnlyDelivery);
        let write_tool: Arc<dyn Tool> = Arc::new(WriteFileTool);
        let mut write_call = ToolCall {
            id: "c_sql_write".into(),
            name: "write".into(),
            arguments: r#"{"path":"ddl/00.sql","content":"CREATE TABLE t(id INT);"}"#.into(),
        };
        let deny = mw.before(&mut write_call, &write_tool, &req_ctx).await;
        assert!(deny.is_deny());
        assert!(deny
            .deny_reason()
            .is_some_and(|r| r.contains("panel-only") && r.contains("sql_script")));

        let publish_tool: Arc<dyn Tool> =
            Arc::new(TeamPublishContractTool::new("sid-preview".into()));
        let mut pub_call = ToolCall {
            id: "c_sql_pub".into(),
            name: "team_publish_contract".into(),
            arguments: r#"{"title":"DDL","schema_or_api":"dbo.Sys_Report","sql_script":"CREATE TABLE dbo.Sys_Report (GUID VARCHAR(36));"}"#.into(),
        };
        let proceed = mw.before(&mut pub_call, &publish_tool, &req_ctx).await;
        assert!(!proceed.is_deny());
    }

    #[test]
    fn extract_round_delivery_sql_prefers_untruncated_delivered_sql_and_rejects_markdown_contract()
    {
        // 构造超过 MAX_CONTRACT_CHARS(3600) 的完整可执行 SQL（包含 T-SQL 注释与多行拼接）
        let mut big_sql = String::from(
            "-- ============================================================\n\
             -- 全新空库纯净建表脚本 (Microsoft SQL Server)\n\
             -- ============================================================\n\
             CREATE TABLE dbo.Sys_Report (\n\
                 GUID VARCHAR(36) NOT NULL PRIMARY KEY,\n\
                 ReportName NVARCHAR(100) NOT NULL\n\
             );\n",
        );
        for i in 0..80 {
            big_sql.push_str(&format!(
                "INSERT INTO dbo.Sys_Report (GUID, ReportName) VALUES ('00000000-0000-0000-0000-{i:012}', N'报表_{i}'\n + N'_明细');\n"
            ));
        }
        assert!(big_sql.chars().count() > super::types::MAX_CONTRACT_CHARS);

        let mut sql_task = dummy_task("t_sql", "sql", vec![]);
        sql_task.delivered_sql = big_sql.clone();

        // 模拟实际线上第 3 期出现过的 Markdown 契约文档（带 ## 标题、REST 路由与 ...[truncated]...）
        let md_contract = TeamContract {
            id: "ctr_sql_1".into(),
            run_id: "r1".into(),
            from_task_id: "t_sql".into(),
            domain: "sql".into(),
            title: "报表中心表结构与接口契约".into(),
            schema_or_api: "## 二、数据库表结构契约（SQL Server，`dbo` 架构）\n\n\
                ### 2.1 `dbo.Sys_Report`（报表目录与 SQL 配置主表）\n\
                - 既有核心列：`GUID VARCHAR(36) PK`\n\
                ...[truncated]...\n\
                ---\n\n\
                ## 三、固定常量标准 UUID 与 REST 接口规范（保持不变）\n\n\
                - **REST 路由**：\n\
                  - `GET /api/report/tree?keyword=&includeDisabled=false`"
                .into(),
            notes: String::new(),
            created_at: "2026-11-30 10:00:00".into(),
        };

        let out =
            super::runner::extract_round_delivery_sql("", &[md_contract.clone()], &[&sql_task]);
        assert!(out.contains("CREATE TABLE dbo.Sys_Report"));
        assert!(out.contains("00000000-0000-0000-0000-000000000079"));
        assert!(!out.contains("## 二、数据库表结构契约"));
        assert!(!out.contains("REST 接口规范"));
        assert!(!out.contains("...[truncated]..."));

        // 即使 SQL 任务尚无 delivered_sql，也不允许把纯 Markdown 契约文档塞进 delivery_sql
        let empty_sql_task = dummy_task("t_sql", "sql", vec![]);
        let out_no_sql =
            super::runner::extract_round_delivery_sql("", &[md_contract], &[&empty_sql_task]);
        assert!(out_no_sql.trim().is_empty());
    }

    #[test]
    fn delivered_sql_persists_untruncated_and_resets_on_new_round() {
        use super::store::*;
        let mut conn = setup_mem_team_db();
        let run = persistence_run();
        let mut t_sql = dummy_task("t_sql", "sql", vec![]);
        t_sql.run_id = run.id.clone();
        t_sql.status = "completed".into();
        create_run_with_tasks_conn(&mut conn, &run, &[t_sql]).unwrap();

        let long_sql = format!(
            "CREATE TABLE dbo.Sys_Big (ID INT PRIMARY KEY);\n{}",
            (0..90)
                .map(|i| format!("INSERT INTO dbo.Sys_Big (ID) VALUES ({i}); -- row_{i}\n"))
                .collect::<String>()
        );
        assert!(long_sql.chars().count() > super::types::MAX_CONTRACT_CHARS);
        update_task_delivered_sql_conn(&conn, "t_sql", &long_sql).unwrap();

        let loaded = load_task_conn(&conn, "t_sql").unwrap().unwrap();
        assert_eq!(loaded.delivered_sql.trim(), long_sql.trim());

        // 原地返工保留 delivered_sql，开启新一期则清空 delivered_sql 防止跨期串味
        schedule_revision_conn(
            &mut conn,
            &run.id,
            &[RevisionTaskTarget {
                task_id: "t_sql".into(),
                note: "原地补索引".into(),
                images: vec![],
                replace_images: false,
                extra_depends_on: vec![],
            }],
            None,
            None,
            true,
            &RevisionRoundOptions {
                in_place_rework: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            load_task_conn(&conn, "t_sql")
                .unwrap()
                .unwrap()
                .delivered_sql
                .trim(),
            long_sql.trim()
        );

        let (_, att) = claim_task_attempt_conn(&conn, "t_sql", "s1", "h1", "running").unwrap();
        finish_task_fenced_conn(
            &conn,
            "t_sql",
            &att,
            "completed",
            "ok",
            None,
            "passed",
            "ok",
            0,
            &[],
            &[],
        )
        .unwrap();

        schedule_revision_conn(
            &mut conn,
            &run.id,
            &[RevisionTaskTarget {
                task_id: "t_sql".into(),
                note: "新一期改表".into(),
                images: vec![],
                replace_images: false,
                extra_depends_on: vec![],
            }],
            None,
            None,
            true,
            &RevisionRoundOptions {
                in_place_rework: false,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(load_task_conn(&conn, "t_sql")
            .unwrap()
            .unwrap()
            .delivered_sql
            .is_empty());
    }

    #[test]
    fn revision_turn_never_falls_back_to_goal_images_and_clears_stale_images() {
        use super::runner::resolve_worker_turn_images;
        use super::store::load_task_conn;
        use rusqlite::params;

        let mut conn = setup_mem_team_db();
        let mut run = persistence_run();
        run.status = "completed".into();
        run.stage = "completed".into();
        run.current_round_no = 2;
        run.goal_images = vec![TeamImage {
            media_type: "image/png".into(),
            data: "ROUND1_GOAL_IMG".into(),
        }];

        let mut sql_task = dummy_task("t_sql", "sql", vec![]);
        sql_task.status = "completed".into();
        sql_task.attempt = 2;
        sql_task.images = vec![TeamImage {
            media_type: "image/png".into(),
            data: "OLD_ERROR_IMG".into(),
        }];

        // Initial run without task.images still falls back to run.goal_images
        let mut initial_task = sql_task.clone();
        initial_task.images.clear();
        initial_task.revision_note.clear();
        assert_eq!(resolve_worker_turn_images(&initial_task, &run).len(), 1);
        assert_eq!(
            resolve_worker_turn_images(&initial_task, &run)[0].data,
            "ROUND1_GOAL_IMG"
        );

        // Revision run without task.images must NOT fall back to stale Round-1 run.goal_images
        let mut rev_no_img = initial_task.clone();
        rev_no_img.revision_note = "修复 05.工资 口径".into();
        assert!(resolve_worker_turn_images(&rev_no_img, &run).is_empty());

        // Revision run with explicit task.images sends ONLY task.images
        let mut rev_with_img = rev_no_img.clone();
        rev_with_img.images = vec![TeamImage {
            media_type: "image/png".into(),
            data: "NEW_WAGE_IMG".into(),
        }];
        assert_eq!(resolve_worker_turn_images(&rev_with_img, &run).len(), 1);
        assert_eq!(
            resolve_worker_turn_images(&rev_with_img, &run)[0].data,
            "NEW_WAGE_IMG"
        );

        // In-place rework with replace_images=true & empty images clears stale task.images
        create_run_with_tasks_conn(&mut conn, &run, &[sql_task]).unwrap();
        schedule_revision_conn(
            &mut conn,
            &run.id,
            &[RevisionTaskTarget {
                task_id: "t_sql".into(),
                note: "原地返工且未附图".into(),
                images: vec![],
                replace_images: true,
                extra_depends_on: vec![],
            }],
            None,
            None,
            true,
            &RevisionRoundOptions {
                in_place_rework: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(load_task_conn(&conn, "t_sql")
            .unwrap()
            .unwrap()
            .images
            .is_empty());

        // Put an image back, complete, then start a new round with replace_images=false & empty images -> must clear stale image
        schedule_revision_conn(
            &mut conn,
            &run.id,
            &[RevisionTaskTarget {
                task_id: "t_sql".into(),
                note: "带旧报错图".into(),
                images: vec![TeamImage {
                    media_type: "image/png".into(),
                    data: "STALE_R2_IMG".into(),
                }],
                replace_images: true,
                extra_depends_on: vec![],
            }],
            None,
            None,
            false,
            &RevisionRoundOptions {
                in_place_rework: true,
                ..Default::default()
            },
        )
        .unwrap();
        let (_, att) = claim_task_attempt_conn(&conn, "t_sql", "s2", "h2", "running").unwrap();
        finish_task_fenced_conn(
            &conn,
            "t_sql",
            &att,
            "completed",
            "ok",
            None,
            "passed",
            "ok",
            0,
            &[],
            &[],
        )
        .unwrap();
        conn.execute(
            "UPDATE team_runs SET status = 'completed', stage = 'completed' WHERE id = ?1",
            params![run.id],
        )
        .unwrap();

        schedule_revision_conn(
            &mut conn,
            &run.id,
            &[RevisionTaskTarget {
                task_id: "t_sql".into(),
                note: "第 3 期新需求无图".into(),
                images: vec![],
                replace_images: false,
                extra_depends_on: vec![],
            }],
            None,
            None,
            true,
            &RevisionRoundOptions {
                in_place_rework: false,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(load_task_conn(&conn, "t_sql")
            .unwrap()
            .unwrap()
            .images
            .is_empty());
    }

    #[test]
    fn same_round_targeted_revision_with_fresh_sessions_rotates_only_selected_targets() {
        use super::store::load_task_conn;

        let mut conn = setup_mem_team_db();
        let mut run = persistence_run();
        run.status = "failed".into();
        run.stage = "executing".into();
        run.current_round_no = 3;

        let mut sql_task = dummy_task("t_sql", "sql", vec![]);
        sql_task.status = "failed".into();
        sql_task.session_id = "team_r1_t_sql_r3-hash-111".into();
        sql_task.project_hash = "1111111111111111".into();
        sql_task.attempt = 2;

        let mut be = dummy_task("t_be", "backend", vec!["t_sql".into()]);
        be.status = "completed".into();
        be.session_id = "team_r1_t_be_r3-hash-222".into();
        be.project_hash = "2222222222222222".into();
        be.attempt = 2;

        create_run_with_tasks_conn(&mut conn, &run, &[sql_task, be]).unwrap();

        let out = schedule_revision_conn(
            &mut conn,
            &run.id,
            &[RevisionTaskTarget {
                task_id: "t_sql".into(),
                note: "重开干净会话重新生成增量脚本".into(),
                images: vec![],
                replace_images: true,
                extra_depends_on: vec![],
            }],
            None,
            None,
            true,
            &RevisionRoundOptions {
                in_place_rework: false,
                fresh_sessions: true,
                ..Default::default()
            },
        )
        .unwrap();

        assert!(!out.starting_new_round);
        assert_eq!(out.next_round_no, 3);
        let retired: Vec<&str> = out
            .retired_sessions
            .iter()
            .map(|r| r.session_id.as_str())
            .collect();
        assert_eq!(retired, vec!["team_r1_t_sql_r3-hash-111"]);
        // 选中目标已清空旧会话以便新开独立对话，未选成员保持原会话不变
        assert!(load_task_conn(&conn, "t_sql")
            .unwrap()
            .unwrap()
            .session_id
            .is_empty());
        assert_eq!(
            load_task_conn(&conn, "t_be").unwrap().unwrap().session_id,
            "team_r1_t_be_r3-hash-222"
        );
    }

    #[test]
    fn new_round_with_atomic_new_tasks_seals_previous_round_increments_round_and_rotates_sessions()
    {
        use super::store::{load_round_conn, load_run_conn, load_task_conn};

        let mut conn = setup_mem_team_db();
        let mut run = persistence_run();
        run.status = "completed".into();
        run.stage = "completed".into();
        run.current_round_no = 2;

        let mut be = dummy_task("t_be", "backend", vec![]);
        be.status = "completed".into();
        be.session_id = "team_r1_t_be_r2-hash-aaa".into();
        be.project_hash = "aaaaaaaaaaaaaaaa".into();
        be.attempt = 2;

        let mut fe = dummy_task("t_fe", "frontend", vec!["t_be".into()]);
        fe.status = "completed".into();
        fe.session_id = "team_r1_t_fe_r2-hash-bbb".into();
        fe.project_hash = "bbbbbbbbbbbbbbbb".into();
        fe.attempt = 2;

        create_run_with_tasks_conn(&mut conn, &run, &[be, fe]).unwrap();

        let mut new_sql = dummy_task("tsk-new-sql-r3", "sql", vec![]);
        new_sql.project_name = "SQL增量脚本".into();

        let out = schedule_revision_conn(
            &mut conn,
            &run.id,
            &[
                RevisionTaskTarget {
                    task_id: "tsk-new-sql-r3".into(),
                    note: "第 3 期新增报表字段 DDL".into(),
                    images: vec![],
                    replace_images: true,
                    extra_depends_on: vec![],
                },
                RevisionTaskTarget {
                    task_id: "t_be".into(),
                    note: "第 3 期后端对接新字段".into(),
                    images: vec![],
                    replace_images: true,
                    extra_depends_on: vec!["tsk-new-sql-r3".into()],
                },
            ],
            None,
            None,
            true,
            &RevisionRoundOptions {
                round_title: Some("第 3 期 · 追加需求".into()),
                round_requirement: Some("增加报表字段与后端统计".into()),
                in_place_rework: false,
                fresh_sessions: true,
                new_tasks: vec![new_sql],
                ..Default::default()
            },
        )
        .unwrap();

        assert!(out.starting_new_round);
        assert_eq!(out.next_round_no, 3);
        assert_eq!(out.created_task_ids, vec!["tsk-new-sql-r3".to_string()]);
        let retired: Vec<&str> = out
            .retired_sessions
            .iter()
            .map(|r| r.session_id.as_str())
            .collect();
        assert_eq!(
            retired,
            vec![
                "sql-session",
                "team_r1_t_be_r2-hash-aaa",
                "team_r1_t_fe_r2-hash-bbb"
            ]
        );

        let run_after = load_run_conn(&conn, &run.id).unwrap().unwrap();
        assert_eq!(run_after.current_round_no, 3);
        assert_eq!(run_after.status, "running");

        // 第 2 期封存快照绝不能混入第 3 期新增成员，且已清空旧 session_id
        let r2 = load_round_conn(&conn, &run.id, 2).unwrap().unwrap();
        assert_eq!(r2.tasks.len(), 2);
        assert!(r2
            .tasks
            .iter()
            .all(|t| t.id != "tsk-new-sql-r3" && t.session_id.is_empty()));

        // 所有老任务旧 session_id 已清空，新增 SQL 任务位于第 1 批，联动后端位于第 2 批
        let sql_after = load_task_conn(&conn, "tsk-new-sql-r3").unwrap().unwrap();
        let be_after = load_task_conn(&conn, "t_be").unwrap().unwrap();
        let fe_after = load_task_conn(&conn, "t_fe").unwrap().unwrap();
        assert_eq!(sql_after.wave, 1);
        assert!(sql_after.session_id.is_empty());
        assert_eq!(be_after.wave, 2);
        assert!(be_after.depends_on.contains(&"tsk-new-sql-r3".to_string()));
        assert!(be_after.session_id.is_empty());
        assert!(fe_after.session_id.is_empty());
    }

    #[test]
    fn round3_sql_extraction_strips_prior_round_ddl_and_blocks_legacy_touched_files() {
        let dir = std::env::temp_dir().join(format!(
            "zap-teams-sql-iso-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let legacy_file = dir.join("01_init_menu.sql");
        std::fs::write(
            &legacy_file,
            "INSERT INTO dbo.Sys_Menu (GUID, MoCode) VALUES ('111', 'BBGL_View');",
        )
        .unwrap();

        let r1_sql = r#"
-- 1. 第 1 期建表与菜单初始化
CREATE TABLE dbo.Report_Template (ID INT PRIMARY KEY, Code NVARCHAR(50));

INSERT INTO dbo.Sys_Menu (GUID, MoCode, MoName)
SELECT '6f29c8a4-3e15-48b2-9d74-51e6a0b3c8d2', 'BBGL_View', N'报表管理'
WHERE NOT EXISTS (SELECT 1 FROM dbo.Sys_Menu WHERE GUID = '6f29c8a4-3e15-48b2-9d74-51e6a0b3c8d2');
"#;

        // 模拟第 3 期 SQL 成员不小心把第 1 期的 Sys_Menu 抄了一遍，外加第 3 期报表 SQL
        let mut t_sql = dummy_task("t_sql_r3", "sql", vec![]);
        t_sql.delivered_sql = r#"
-- 误抄的第 1 期菜单
INSERT INTO dbo.Sys_Menu (GUID, MoCode, MoName)
SELECT '6f29c8a4-3e15-48b2-9d74-51e6a0b3c8d2', 'BBGL_View', N'报表管理'
WHERE NOT EXISTS (SELECT 1 FROM dbo.Sys_Menu WHERE GUID = '6f29c8a4-3e15-48b2-9d74-51e6a0b3c8d2');

-- 第 3 期新增报表 SQL
INSERT INTO dbo.Report_Template (ID, Code) VALUES (411, N'0411.员工名单');
INSERT INTO dbo.Report_Template (ID, Code) VALUES (501, N'0501.工资报表');
"#
        .to_string();

        // 老成员参与第 3 期但本期没写文件（round_touched_files 为空，touched_files 残留第 1 期 .sql 文件）
        let mut t_legacy = dummy_task("t_be_old", "backend", vec![]);
        t_legacy.working_dir = dir.to_string_lossy().to_string();
        t_legacy.touched_files = vec!["01_init_menu.sql".to_string()];
        t_legacy.round_touched_files = vec![];

        let out = super::runner::extract_round_delivery_sql_scoped(
            "",
            &[],
            &[&t_sql, &t_legacy],
            false,
            &[r1_sql],
        );
        let _ = std::fs::remove_dir_all(&dir);

        assert!(
            !out.contains("BBGL_View"),
            "第 3 期可上线 SQL 绝不能混入第 1 期的 Sys_Menu 或历史 .sql 文件: {out}"
        );
        assert!(out.contains("0411.员工名单"));
        assert!(out.contains("0501.工资报表"));
    }

    #[test]
    fn rework_sql_dual_block_and_auto_diff_extraction_and_prompt_isolation() {
        let baseline_r3 = r#"
-- 报表 0411
INSERT INTO dbo.Report_Template (ID, Code, Name) VALUES (411, '0411', N'员工名单旧名');

-- 报表 0501
INSERT INTO dbo.Report_Template (ID, Code, Name) VALUES (501, '0501', N'工资报表');
"#;

        // 1. 显式双块 ```sql:fix``` + ```sql:full```
        let dual_reply = r#"
已修复 0411 报表名称：

```sql:fix
-- 修复 0411 报表名称
INSERT INTO dbo.Report_Template (ID, Code, Name) VALUES (411, '0411', N'0411.员工名单');
```

```sql:full
-- 报表 0411（已修正）
INSERT INTO dbo.Report_Template (ID, Code, Name) VALUES (411, '0411', N'0411.员工名单');

-- 报表 0501（保持不变）
INSERT INTO dbo.Report_Template (ID, Code, Name) VALUES (501, '0501', N'工资报表');
```
"#;
        let parts = super::runner::extract_sql_delivery_parts(dual_reply, baseline_r3, true);
        assert!(parts.patch_sql.contains("0411.员工名单"));
        assert!(!parts.patch_sql.contains("0501"));
        assert!(parts.full_sql.contains("0411.员工名单"));
        assert!(parts.full_sql.contains("0501"));

        // 2. 单块输出时，自动语句级 Diff 提取变更 SQL 作为 patch_sql
        let single_reply = r#"
```sql
INSERT INTO dbo.Report_Template (ID, Code, Name) VALUES (411, '0411', N'0411.员工名单');
INSERT INTO dbo.Report_Template (ID, Code, Name) VALUES (501, '0501', N'工资报表');
```
"#;
        let auto_diff = super::runner::extract_sql_delivery_parts(single_reply, baseline_r3, true);
        assert!(auto_diff.patch_sql.contains("0411.员工名单"));
        assert!(
            !auto_diff.patch_sql.contains("0501"),
            "未改动的 0501 语句不应出现在返工问题补丁中: {}",
            auto_diff.patch_sql
        );
        assert!(auto_diff.full_sql.contains("0501"));

        // 3. 仅给 ```sql:fix``` 时，不覆写丢失原完整 SQL
        let fix_only =
            "```sql:fix\nUPDATE dbo.Report_Template SET Name = N'新名' WHERE ID = 411;\n```";
        let only_parts = super::runner::extract_sql_delivery_parts(fix_only, baseline_r3, true);
        assert!(only_parts.patch_sql.contains("WHERE ID = 411"));
        assert!(only_parts.full_sql.is_empty());

        // 4. 第 3 期 SQL 成员无论 compact 开/关都不应被灌入第 1 期建表草案
        let mut run = persistence_run();
        run.current_round_no = 3;
        run.sql_schema_draft = "CREATE TABLE dbo.Phase1_Table (ID INT);".into();
        let mut t_sql = dummy_task("t_sql", "sql", vec![]);
        t_sql.revision_note = "修复 0411 报表名称".into();
        t_sql.delivered_sql = baseline_r3.into();
        let (sql_sec_non_compact, _, _, dom_sec, ctr_sec) =
            super::prompts::build_worker_sections(&run, &t_sql, false, &[], &[], false);
        assert!(!sql_sec_non_compact.contains("Phase1_Table"));
        assert!(sql_sec_non_compact.contains("Current Round 3 Baseline SQL"));
        assert!(dom_sec.contains("Round 3 Incremental Isolation"));
        assert!(ctr_sec.contains("sql:fix") && ctr_sec.contains("sql:full"));
    }

    #[test]
    fn round_duration_secs_tracks_active_time_across_rework_and_resets_on_new_round() {
        use super::store::{load_round_conn, load_task_conn};
        let mut conn = setup_mem_team_db();
        let mut run = persistence_run();
        run.status = "running".into();
        run.current_round_no = 3;
        let mut fe = dummy_task("t_fe", "frontend", vec![]);
        fe.status = "pending".into();
        create_run_with_tasks_conn(&mut conn, &run, &[fe]).unwrap();

        // 第 3 期首次运行：模拟 5 分钟活跃执行（通过手动回拨 active_started_at 5 分钟前测试结算）
        let (_, att1) = claim_task_attempt_conn(&conn, "t_fe", "sid1", "h1", "running").unwrap();
        let five_min_ago = (chrono::Local::now() - chrono::Duration::seconds(300))
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
        conn.execute(
            "UPDATE team_tasks SET started_at = ?1, active_started_at = ?1 WHERE id = 't_fe'",
            rusqlite::params![five_min_ago],
        )
        .unwrap();
        finish_task_fenced_conn(
            &conn,
            "t_fe",
            &att1,
            "completed",
            "ok",
            None,
            "passed",
            "ok",
            0,
            &[],
            &[],
        )
        .unwrap();
        let after_first = load_task_conn(&conn, "t_fe").unwrap().unwrap();
        assert!(
            (298..=310).contains(&after_first.round_duration_secs),
            "首次完成应结算 ~300 秒，实际={}",
            after_first.round_duration_secs
        );
        assert!(after_first.active_started_at.is_empty());

        // 标记第 3 期完成，并模拟隔夜后发起第 3 期原地返工：保留本期累计 300 秒，绝不计入隔夜空闲
        conn.execute(
            "UPDATE team_runs SET status = 'completed' WHERE id = 'r1'",
            [],
        )
        .unwrap();
        schedule_revision_conn(
            &mut conn,
            "r1",
            &[RevisionTaskTarget {
                task_id: "t_fe".into(),
                note: "第 3 期返工微调".into(),
                images: vec![],
                replace_images: false,
                extra_depends_on: vec![],
            }],
            None,
            None,
            true,
            &RevisionRoundOptions {
                in_place_rework: true,
                fresh_sessions: false,
                ..Default::default()
            },
        )
        .unwrap();
        let after_rework_sched = load_task_conn(&conn, "t_fe").unwrap().unwrap();
        assert_eq!(
            after_rework_sched.round_duration_secs,
            after_first.round_duration_secs
        );
        assert!(after_rework_sched.active_started_at.is_empty());
        assert!(after_rework_sched.finished_at.is_empty());

        // 返工执行 120 秒完成：累计应约 420 秒
        let (_, att2) = claim_task_attempt_conn(&conn, "t_fe", "sid1", "h1", "running").unwrap();
        let two_min_ago = (chrono::Local::now() - chrono::Duration::seconds(120))
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
        conn.execute(
            "UPDATE team_tasks SET active_started_at = ?1 WHERE id = 't_fe'",
            rusqlite::params![two_min_ago],
        )
        .unwrap();
        finish_task_fenced_conn(
            &conn,
            "t_fe",
            &att2,
            "completed",
            "ok2",
            None,
            "passed",
            "ok2",
            0,
            &[],
            &[],
        )
        .unwrap();
        let after_rework_done = load_task_conn(&conn, "t_fe").unwrap().unwrap();
        assert!(
            (418..=435).contains(&after_rework_done.round_duration_secs),
            "返工完成后应精准累计两段实际耗时 ~420 秒，实际={}",
            after_rework_done.round_duration_secs
        );

        // 发起第 4 期：封存第 3 期快照耗时，并将第 4 期参与成员耗时归零、清空第 3 期 started_at
        conn.execute(
            "UPDATE team_runs SET status = 'completed' WHERE id = 'r1'",
            [],
        )
        .unwrap();
        schedule_revision_conn(
            &mut conn,
            "r1",
            &[RevisionTaskTarget {
                task_id: "t_fe".into(),
                note: "第 4 期全新功能".into(),
                images: vec![],
                replace_images: false,
                extra_depends_on: vec![],
            }],
            None,
            None,
            true,
            &RevisionRoundOptions {
                in_place_rework: false,
                fresh_sessions: true,
                ..Default::default()
            },
        )
        .unwrap();
        let r3_snap = load_round_conn(&conn, "r1", 3).unwrap().unwrap();
        let r3_fe = r3_snap.tasks.iter().find(|t| t.id == "t_fe").unwrap();
        assert!((418..=435).contains(&r3_fe.duration_secs));

        let r4_fe = load_task_conn(&conn, "t_fe").unwrap().unwrap();
        assert_eq!(r4_fe.round_duration_secs, 0);
        assert!(r4_fe.started_at.is_empty());
        assert!(r4_fe.finished_at.is_empty());
        assert!(r4_fe.active_started_at.is_empty());
    }

    #[test]
    fn bound_projects_persist_across_creation_and_merge_on_append_and_revision() {
        let mut conn = setup_mem_team_db();
        let mut run = persistence_run();
        run.id = "r_bp".to_string();
        run.bound_projects = vec![
            super::types::TeamProjectPreset {
                id: "p1".into(),
                name: "JAVA".into(),
                domain: "backend".into(),
                working_dir: "D:/work/JAVA".into(),
                agent_id: "backend_dabai".into(),
                avatar_id: String::new(),
                model: String::new(),
                notes: String::new(),
                sort_order: 0,
                updated_at: String::new(),
            },
            super::types::TeamProjectPreset {
                id: "p2".into(),
                name: "report-web".into(),
                domain: "frontend".into(),
                working_dir: "D:/work/report-web".into(),
                agent_id: "none".into(),
                avatar_id: String::new(),
                model: String::new(),
                notes: String::new(),
                sort_order: 1,
                updated_at: String::new(),
            },
        ];
        // 第 1 期只创建后端任务，前端项目未出场但仍须永久保留在 run.bound_projects 中
        let mut be = dummy_task("t_be", "backend", vec![]);
        be.run_id = "r_bp".into();
        be.working_dir = "D:/work/JAVA".into();
        be.project_name = "JAVA".into();
        create_run_with_tasks_conn(&mut conn, &run, &[be]).unwrap();

        let loaded = load_run_conn(&conn, "r_bp").unwrap().unwrap();
        assert_eq!(loaded.bound_projects.len(), 2);
        assert!(loaded
            .bound_projects
            .iter()
            .any(|p| p.working_dir == "D:/work/report-web"));

        // 后续追加移动端新成员时，原有绑定项目不丢失且新目录自动并入
        let mut mob = dummy_task("t_mob", "mobile", vec![]);
        mob.run_id = "r_bp".into();
        mob.working_dir = "D:/work/uniapp".into();
        mob.project_name = "uniapp".into();
        append_tasks_to_run_conn(&mut conn, "r_bp", &[mob], None, None).unwrap();

        let after_append = load_run_conn(&conn, "r_bp").unwrap().unwrap();
        assert_eq!(after_append.bound_projects.len(), 3);
        assert!(after_append
            .bound_projects
            .iter()
            .any(|p| p.working_dir == "D:/work/JAVA"));
        assert!(after_append
            .bound_projects
            .iter()
            .any(|p| p.working_dir == "D:/work/report-web"));
        assert!(after_append
            .bound_projects
            .iter()
            .any(|p| p.working_dir == "D:/work/uniapp"));
    }

    #[test]
    fn concurrent_contract_drift_sync_skips_readonly_uninvolved_round2_and_dedups_retries() {
        use super::runner::schedule_concurrent_contract_sync_conn;
        use super::store::load_tasks_for_run_conn;
        use std::collections::HashSet;

        let tmp = std::env::temp_dir().join(format!(
            "zap_drift_sync_test_{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let fe_file = tmp.join("NoticeList.vue");
        std::fs::write(&fe_file, "fetch('/api/notice/list')").unwrap();
        let wd = tmp.to_string_lossy().replace('\\', "/");

        let mut conn = setup_mem_team_db();
        let mut run = persistence_run();
        run.id = "r_drift".into();
        run.mode = "pipeline".into();
        run.current_round_no = 1;
        run.interface_spec = "GET /api/notice/list".into();

        // 1. 纯只读梳理前端（touched_files 和 round_touched_files 均为空）：即使后端发布了新路径也不得误触发漂移唤醒
        let mut be = dummy_task("t_be", "backend", vec![]);
        be.run_id = "r_drift".into();
        be.status = "completed".into();
        be.working_dir = wd.clone();

        let mut fe_readonly = dummy_task("t_fe_ro", "frontend", vec![]);
        fe_readonly.run_id = "r_drift".into();
        fe_readonly.status = "completed".into();
        fe_readonly.working_dir = wd.clone();

        let mut fe_coding = dummy_task("t_fe_code", "frontend", vec![]);
        fe_coding.run_id = "r_drift".into();
        fe_coding.status = "completed".into();
        fe_coding.working_dir = wd.clone();
        fe_coding.touched_files = vec!["NoticeList.vue".into()];
        fe_coding.round_touched_files = vec!["NoticeList.vue".into()];

        create_run_with_tasks_conn(
            &mut conn,
            &run,
            &[be.clone(), fe_readonly.clone(), fe_coding.clone()],
        )
        .unwrap();

        upsert_contract_conn(
            &conn,
            "r_drift",
            "t_be",
            "backend",
            "后端实际落地接口",
            "POST /api/v2/notice/export",
            "路径调整为 /api/v2/notice/export",
        )
        .unwrap();

        let tasks_r1 = load_tasks_for_run_conn(&conn, "r_drift").unwrap();
        let scheduled = schedule_concurrent_contract_sync_conn(
            &conn,
            "r_drift",
            &run,
            &tasks_r1,
            &HashSet::new(),
        )
        .unwrap();
        // 仅真正改了前端代码且缺失新路径的 t_fe_code 被唤醒；只读 t_fe_ro 绝不误唤醒
        assert_eq!(scheduled, vec!["t_fe_code".to_string()]);

        // 2. 模拟 429 重试/重启后内存 already_synced 清空且 t_fe_code 重新变为 completed：
        // 持久化 team_events 已记录该契约版本的 contract_drift_sync，不得再次重复唤醒
        conn.execute(
            "UPDATE team_tasks SET status = 'completed' WHERE id = 't_fe_code'",
            [],
        )
        .unwrap();
        let tasks_after_retry = load_tasks_for_run_conn(&conn, "r_drift").unwrap();
        let scheduled_again = schedule_concurrent_contract_sync_conn(
            &conn,
            "r_drift",
            &run,
            &tasks_after_retry,
            &HashSet::new(),
        )
        .unwrap();
        assert!(
            scheduled_again.is_empty(),
            "already synced contract must not re-trigger after retry/restart"
        );

        // 3. 第 2 期单成员定向改造（仅 general 参与，前端未参与）：即使后端契约时间晚于第 1 期且前端有历史改过的文件，也不得唤醒未参与前端
        let mut gen = dummy_task("t_gen", "general", vec![]);
        gen.run_id = "r_drift".into();
        gen.status = "completed".into();
        gen.working_dir = wd.clone();
        append_tasks_to_run_conn(&mut conn, "r_drift", &[gen], None, None).unwrap();
        conn.execute(
            "UPDATE team_runs SET status = 'completed', current_round_no = 1 WHERE id = 'r_drift'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE team_tasks SET status = 'completed' WHERE run_id = 'r_drift'",
            [],
        )
        .unwrap();
        schedule_revision_conn(
            &mut conn,
            "r_drift",
            &[RevisionTaskTarget {
                task_id: "t_gen".into(),
                note: "补齐第2期总装文档".into(),
                images: vec![],
                replace_images: false,
                extra_depends_on: vec![],
            }],
            None,
            None,
            true,
            &RevisionRoundOptions {
                round_requirement: Some("补齐第2期总装文档".into()),
                round_title: Some("第2期文档总装".into()),
                ..Default::default()
            },
        )
        .unwrap();
        // 模拟 t_gen 完成第 2 期，并清除第 1 期同步事件以验证纯靠期次参与隔离也能挡住未参与前端
        conn.execute(
            "DELETE FROM team_events WHERE run_id = 'r_drift' AND kind = 'contract_drift_sync'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE team_tasks SET status = 'completed' WHERE id = 't_gen'",
            [],
        )
        .unwrap();
        let run_r2 = load_run_conn(&conn, "r_drift").unwrap().unwrap();
        assert_eq!(run_r2.current_round_no, 2);
        let tasks_r2 = load_tasks_for_run_conn(&conn, "r_drift").unwrap();
        let scheduled_r2 = schedule_concurrent_contract_sync_conn(
            &conn,
            "r_drift",
            &run_r2,
            &tasks_r2,
            &HashSet::new(),
        )
        .unwrap();
        assert!(
            scheduled_r2.is_empty(),
            "uninvolved round-1 frontends must never be woken in round-2 single-member revision"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn lead_session_id_persists_in_sqlite_and_tracks_replaced_session() {
        use super::store::*;
        let mut conn = setup_mem_team_db();
        let mut run = persistence_run();
        run.id = "r_lead_sess".into();
        run.lead_session_id = "team_lead_plan_first".into();
        create_run_with_tasks_conn(&mut conn, &run, &[]).unwrap();

        let loaded = load_run_conn(&conn, "r_lead_sess").unwrap().unwrap();
        assert_eq!(loaded.lead_session_id, "team_lead_plan_first");

        let list = list_runs_conn(&conn, 10).unwrap();
        assert_eq!(
            list.iter()
                .find(|r| r.id == "r_lead_sess")
                .unwrap()
                .lead_session_id,
            "team_lead_plan_first"
        );

        let (updated, prev) =
            update_run_lead_session_conn(&conn, "r_lead_sess", "team_lead_rev_second").unwrap();
        assert!(updated);
        assert_eq!(prev.as_deref(), Some("team_lead_plan_first"));

        let reloaded = load_run_conn(&conn, "r_lead_sess").unwrap().unwrap();
        assert_eq!(reloaded.lead_session_id, "team_lead_rev_second");

        let (missing_ok, missing_prev) =
            update_run_lead_session_conn(&conn, "run_nonexistent", "team_lead_other").unwrap();
        assert!(!missing_ok);
        assert!(missing_prev.is_none());
    }
}
