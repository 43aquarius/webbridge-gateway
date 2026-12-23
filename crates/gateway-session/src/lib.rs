pub mod compaction;
pub mod hash_chain;
pub mod router;
pub mod sanitize;
pub mod store;

pub use compaction::{advance_compaction_on_failure, should_compact, CompactionPlan, CompactionStage};
pub use hash_chain::{common_prefix_len, compute_rolling_hashes, next_message_hash};
pub use router::{RouteDecision, SessionRouter, TabStatus};
pub use sanitize::{
    is_never_upload_path, redact_secrets, sanitize_error_detail, sanitize_filename,
    sanitize_web_url, DEFAULT_NEVER_UPLOAD_GLOBS,
};
pub use store::{SessionStore, SnapshotMode, StorageConfig, TurnAuditRecord};

#[cfg(test)]
mod tests {
    use super::*;
    use gateway_core::{
        CanonicalMessage, CanonicalRequest, ContentPart, IngressProtocol, ProtocolExtensions,
        ReasoningConfig, RequestIdentity, ResponseFormat, Role, SamplingParams, ToolChoice,
    };
    use serde_json::json;

    fn make_req(session_id: Option<&str>, agent_id: Option<&str>, msgs: &[&str]) -> CanonicalRequest {
        CanonicalRequest {
            request_id: "req_1".into(),
            idempotency_key: None,
            identity: RequestIdentity {
                session_id: session_id.map(ToString::to_string),
                agent_id: agent_id.map(ToString::to_string),
                user_scope: "user_a".into(),
                ..Default::default()
            },
            protocol: IngressProtocol::OpenAiChat,
            model: "web/deepseek".into(),
            web_model: None,
            stream: true,
            system_blocks: Vec::new(),
            messages: msgs
                .iter()
                .enumerate()
                .map(|(i, m)| CanonicalMessage {
                    role: if i % 2 == 0 {
                        Role::User
                    } else {
                        Role::Assistant
                    },
                    parts: vec![ContentPart::Text {
                        text: (*m).into(),
                        citations: Vec::new(),
                    }],
                    item_meta: None,
                })
                .collect(),
            tools: Vec::new(),
            tool_choice: ToolChoice::Auto,
            parallel_tool_calls: Some(true),
            response_format: ResponseFormat::Text,
            sampling: SamplingParams::default(),
            reasoning: ReasoningConfig::default(),
            extensions: ProtocolExtensions::default(),
            raw_body_passthrough: None,
        }
    }

    #[test]
    fn identical_anonymous_sessions_never_cross_talk_when_ambiguous() {
        let mut router = SessionRouter::default();

        // 两个无 ID 会话发出完全相同的首轮提问 -> 必须各自新建独立 Tab
        let req1 = make_req(None, None, &["你好"]);
        let d1 = router.route(&req1);
        let tab1 = match d1 {
            RouteDecision::NewTab { tab_id, .. } => tab_id,
            other => panic!("expected NewTab, got {other:?}"),
        };
        let req2 = make_req(None, None, &["你好"]);
        let d2 = router.route(&req2);
        let tab2 = match d2 {
            RouteDecision::NewTab { tab_id, .. } => tab_id,
            other => panic!("expected NewTab, got {other:?}"),
        };
        assert_ne!(tab1, tab2);

        // 两个无 ID 会话获得了完全相同的首轮回复并回到 idle
        let after_turn1 = make_req(None, None, &["你好", "你好！有什么可以帮你？"]);
        let h_after = compute_rolling_hashes(&after_turn1);
        router.complete_turn(&tab1, h_after.clone(), None, 20);
        router.complete_turn(&tab2, h_after, None, 20);

        // 下一轮请求与两个 idle Tab 的最大公共前缀完全等长 (|C| == 2) -> 必须安全新建分支，绝不猜选复用
        let turn2 = make_req(None, None, &["你好", "你好！有什么可以帮你？", "继续"]);
        let d3 = router.route(&turn2);
        assert!(matches!(d3, RouteDecision::NewTab { diff_kind: "fork", .. }));
    }

    #[test]
    fn unique_max_prefix_anonymous_session_reuses_tab() {
        let mut router = SessionRouter::default();
        let r1 = make_req(None, None, &["帮我分析 Cargo.toml"]);
        let tab1 = match router.route(&r1) {
            RouteDecision::NewTab { tab_id, .. } => tab_id,
            _ => unreachable!(),
        };
        let after1 = make_req(None, None, &["帮我分析 Cargo.toml", "好的，我来看看。"]);
        router.complete_turn(&tab1, compute_rolling_hashes(&after1), None, 40);

        let r2 = make_req(
            None,
            None,
            &["帮我分析 Cargo.toml", "好的，我来看看。", "再看下依赖版本"],
        );
        match router.route(&r2) {
            RouteDecision::ReuseTab {
                tab_id,
                matched_prefix_len,
                diff_kind,
                ..
            } => {
                assert_eq!(tab_id, tab1);
                assert_eq!(matched_prefix_len, 2);
                assert_eq!(diff_kind, "append");
            }
            other => panic!("expected unique ReuseTab, got {other:?}"),
        }
    }

    #[test]
    fn redacts_secrets_and_blocks_never_upload_globs() {
        let globs: Vec<String> = DEFAULT_NEVER_UPLOAD_GLOBS
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        assert!(is_never_upload_path("C:\\repo\\.env.local", &globs));
        assert!(is_never_upload_path("/home/u/certs/server.pem", &globs));
        assert!(!is_never_upload_path("src/main.rs", &globs));

        let raw = "key=sk-1234567890abcdef123456 and ghp_abcdefghijklmnopqrstuvwxyz123456";
        let (clean, n) = redact_secrets(raw);
        assert_eq!(n, 2);
        assert!(!clean.contains("sk-1234567890"));
        assert!(!clean.contains("ghp_abcdef"));
    }

    #[test]
    fn sqlite_wal_memory_only_keeps_snapshots_off_disk_and_sanitizes_metadata() {
        let store = SessionStore::open(StorageConfig {
            sqlite_path: ":memory:".into(),
            snapshot_mode: SnapshotMode::MemoryOnly,
            snapshot_ttl_secs: 60,
            hash_session_ids_in_db: true,
        })
        .unwrap();

        store
            .save_response_snapshot("resp_1", "sess_1", json!({"text": "secret body"}))
            .unwrap();
        assert_eq!(store.sqlite_snapshot_row_count(), 0);
        let loaded = store.load_response_snapshot("resp_1").unwrap();
        assert_eq!(loaded.0, "sess_1");

        store
            .record_turn_audit(&TurnAuditRecord {
                request_id: "req_1".into(),
                idempotency_key: None,
                session_id: Some("sess_1".into()),
                tab_id: Some("tab_1".into()),
                protocol: "openai_chat".into(),
                route_target: "web/deepseek".into(),
                diff_kind: Some("new".into()),
                token_accuracy: "local_approximate".into(),
                input_tokens: Some(100),
                output_tokens: Some(50),
                attach_count: 0,
                tool_call_count: 1,
                degraded_features: None,
                ttft_ms: Some(120),
                total_ms: Some(800),
                lifecycle_end_state: "completed".into(),
                error_code: None,
                error_summary: Some("failed with token sk-1234567890abcdef123456".into()),
            })
            .unwrap();
        assert_eq!(store.audit_row_count(), 1);
    }

    #[test]
    fn compaction_degrades_through_snapshot_to_tail_window() {
        assert!(should_compact(30, 30, 1000, 128000, 0.75));
        assert!(should_compact(5, 30, 100000, 128000, 0.75));
        assert!(!should_compact(5, 30, 10000, 128000, 0.75));

        let req = make_req(None, None, &["m1", "a1", "m2", "a2", "m3"]);
        let p1 = advance_compaction_on_failure(CompactionStage::CompactSummarizing, &req.messages, 2);
        assert_eq!(p1.stage, CompactionStage::FallbackSnapshotFile);
        assert!(p1.snapshot_markdown.as_deref().unwrap().contains("m1"));

        let p2 = advance_compaction_on_failure(p1.stage, &req.messages, 2);
        assert_eq!(p2.stage, CompactionStage::DegradedTailWindow);
        assert_eq!(p2.tail_messages.len(), 2);
    }
}
