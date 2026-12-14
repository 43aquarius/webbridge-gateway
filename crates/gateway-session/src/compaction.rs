use gateway_core::CanonicalMessage;

/// 主动换页压缩状态机（v1.2.1 5.3 节）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionStage {
    CompactSummarizing,
    FallbackSnapshotFile,
    DegradedTailWindow,
    OpeningNewTab,
    SeedingNewTab,
    Completed,
}

#[derive(Debug, Clone)]
pub struct CompactionPlan {
    pub stage: CompactionStage,
    pub seed_summary: Option<String>,
    pub snapshot_markdown: Option<String>,
    pub tail_messages: Vec<CanonicalMessage>,
}

/// 判断当前 Tab 是否达到主动换页阈值（轮数或估算 Token 占比）
pub fn should_compact(
    turn_count: usize,
    max_turns_per_tab: usize,
    est_tokens: usize,
    context_limit: usize,
    compact_ratio: f32,
) -> bool {
    if max_turns_per_tab > 0 && turn_count >= max_turns_per_tab {
        return true;
    }
    if context_limit > 0 {
        let threshold = (context_limit as f32 * compact_ratio.clamp(0.3, 0.95)) as usize;
        return est_tokens >= threshold;
    }
    false
}

/// 换页降级推进：摘要失败 -> 打包 .md 快照附件 -> 再失败则保留最近 K 轮尾部窗口
pub fn advance_compaction_on_failure(
    current: CompactionStage,
    messages: &[CanonicalMessage],
    tail_k: usize,
) -> CompactionPlan {
    match current {
        CompactionStage::CompactSummarizing => {
            let mut md = String::from("# WebBridge Conversation Snapshot\n\n");
            for (i, m) in messages.iter().enumerate() {
                md.push_str(&format!("## Turn {} ({:?})\n", i + 1, m.role));
                for p in &m.parts {
                    if let gateway_core::ContentPart::Text { text, .. } = p {
                        md.push_str(text);
                        md.push_str("\n\n");
                    }
                }
            }
            CompactionPlan {
                stage: CompactionStage::FallbackSnapshotFile,
                seed_summary: None,
                snapshot_markdown: Some(md),
                tail_messages: Vec::new(),
            }
        }
        CompactionStage::FallbackSnapshotFile => {
            let start = messages.len().saturating_sub(tail_k.max(2));
            CompactionPlan {
                stage: CompactionStage::DegradedTailWindow,
                seed_summary: None,
                snapshot_markdown: None,
                tail_messages: messages[start..].to_vec(),
            }
        }
        _ => CompactionPlan {
            stage: CompactionStage::OpeningNewTab,
            seed_summary: None,
            snapshot_markdown: None,
            tail_messages: Vec::new(),
        },
    }
}
