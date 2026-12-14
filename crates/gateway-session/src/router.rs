use crate::hash_chain::{common_prefix_len, compute_rolling_hashes};
use gateway_core::CanonicalRequest;
use std::collections::HashMap;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabStatus {
    Idle,
    Busy,
    Dirty,
    Archived,
}

#[derive(Debug, Clone)]
pub struct SessionTabRecord {
    pub tab_id: String,
    pub gateway_session_id: String,
    pub user_scope: String,
    pub route_key: Option<String>,
    pub rolling_hashes: Vec<String>,
    pub status: TabStatus,
    pub turn_count: usize,
    pub est_tokens: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteDecision {
    /// 命中唯一匹配或显式会话路由，复用该 Tab 并增量发送 delta
    ReuseTab {
        gateway_session_id: String,
        tab_id: String,
        matched_prefix_len: usize,
        diff_kind: &'static str,
    },
    /// 新建独立会话/分支 Tab（首轮无 ID、无匹配或出现 >=2 个等长最大前缀候选）
    NewTab {
        gateway_session_id: String,
        tab_id: String,
        diff_kind: &'static str,
    },
}

/// 分离身份路由器（v1.2.1 严格无 LRU 猜选）：
/// 1) 显式 (user_scope, session_id, agent_id|"main") -> 唯一定位
/// 2) previous_response_id -> 反查快照对应会话
/// 3) 无独立会话 ID -> 首轮必新建；多轮仅当最大公共前缀候选集 |C| == 1 且 k_max == tab.len && n > k_max 才复用
#[derive(Default)]
pub struct SessionRouter {
    tabs: HashMap<String, SessionTabRecord>,
    by_route_key: HashMap<String, String>, // route_key -> tab_id
    response_to_tab: HashMap<String, String>,
}

impl SessionRouter {
    pub fn route(&mut self, req: &CanonicalRequest) -> RouteDecision {
        let req_hashes = compute_rolling_hashes(req);
        let n = req.messages.len();

        // 1) 有原生独立会话 ID
        if let Some(route_key) = req.identity.explicit_route_key() {
            if let Some(tab_id) = self.by_route_key.get(&route_key).cloned() {
                if let Some(tab) = self.tabs.get_mut(&tab_id) {
                    if tab.status != TabStatus::Archived {
                        let k = common_prefix_len(&tab.rolling_hashes, &req_hashes);
                        let tab_msg_len = tab.rolling_hashes.len().saturating_sub(1);
                        tab.status = TabStatus::Busy;
                        let diff_kind = if k == tab_msg_len && n > k {
                            "append"
                        } else {
                            "fork"
                        };
                        return RouteDecision::ReuseTab {
                            gateway_session_id: tab.gateway_session_id.clone(),
                            tab_id: tab.tab_id.clone(),
                            matched_prefix_len: k,
                            diff_kind,
                        };
                    }
                }
            }
            let sid = format!("sess_{}", Uuid::new_v4().simple());
            let tid = format!("tab_{}", Uuid::new_v4().simple());
            self.by_route_key.insert(route_key.clone(), tid.clone());
            self.tabs.insert(
                tid.clone(),
                SessionTabRecord {
                    tab_id: tid.clone(),
                    gateway_session_id: sid.clone(),
                    user_scope: req.identity.user_scope.clone(),
                    route_key: Some(route_key),
                    rolling_hashes: req_hashes,
                    status: TabStatus::Busy,
                    turn_count: 0,
                    est_tokens: 0,
                },
            );
            return RouteDecision::NewTab {
                gateway_session_id: sid,
                tab_id: tid,
                diff_kind: "new",
            };
        }

        // 2) 仅有 previous_response_id
        if let Some(prev_id) = req.identity.previous_response_id.as_deref() {
            if let Some(tab_id) = self.response_to_tab.get(prev_id).cloned() {
                if let Some(tab) = self.tabs.get_mut(&tab_id) {
                    if tab.status == TabStatus::Idle {
                        let k = common_prefix_len(&tab.rolling_hashes, &req_hashes);
                        tab.status = TabStatus::Busy;
                        return RouteDecision::ReuseTab {
                            gateway_session_id: tab.gateway_session_id.clone(),
                            tab_id: tab.tab_id.clone(),
                            matched_prefix_len: k,
                            diff_kind: "append",
                        };
                    }
                }
            }
        }

        // 3) 无独立会话 ID（严禁 LRU 猜选）
        if n <= 1 {
            return self.allocate_anonymous_tab(&req.identity.user_scope, req_hashes, "new");
        }

        let mut k_max: usize = 0;
        let mut candidates: Vec<(String, usize, usize)> = Vec::new();
        for tab in self.tabs.values() {
            if tab.status != TabStatus::Idle || tab.user_scope != req.identity.user_scope {
                continue;
            }
            if tab.route_key.is_some() {
                continue;
            }
            let k = common_prefix_len(&tab.rolling_hashes, &req_hashes);
            if k >= 1 {
                if k > k_max {
                    k_max = k;
                    candidates.clear();
                    candidates.push((
                        tab.tab_id.clone(),
                        k,
                        tab.rolling_hashes.len().saturating_sub(1),
                    ));
                } else if k == k_max {
                    candidates.push((
                        tab.tab_id.clone(),
                        k,
                        tab.rolling_hashes.len().saturating_sub(1),
                    ));
                }
            }
        }

        // 严格唯一最大公共前缀：|C| == 1 且 k_max == tab.len 且 n > k_max
        if candidates.len() == 1 {
            let (ref tid, k, tab_len) = candidates[0];
            if k == tab_len && n > k {
                if let Some(tab) = self.tabs.get_mut(tid) {
                    tab.status = TabStatus::Busy;
                    return RouteDecision::ReuseTab {
                        gateway_session_id: tab.gateway_session_id.clone(),
                        tab_id: tab.tab_id.clone(),
                        matched_prefix_len: k,
                        diff_kind: "append",
                    };
                }
            }
        }

        // |C| == 0 或 |C| >= 2：一律安全新建分支 Tab，绝不猜选复用
        self.allocate_anonymous_tab(&req.identity.user_scope, req_hashes, "fork")
    }

    pub fn complete_turn(
        &mut self,
        tab_id: &str,
        updated_hashes: Vec<String>,
        response_id: Option<&str>,
        est_tokens: usize,
    ) {
        if let Some(tab) = self.tabs.get_mut(tab_id) {
            tab.rolling_hashes = updated_hashes;
            tab.status = TabStatus::Idle;
            tab.turn_count += 1;
            tab.est_tokens = est_tokens;
        }
        if let Some(rid) = response_id {
            self.response_to_tab
                .insert(rid.to_string(), tab_id.to_string());
        }
    }

    pub fn release_tab(&mut self, tab_id: &str, status: TabStatus) {
        if let Some(tab) = self.tabs.get_mut(tab_id) {
            tab.status = status;
        }
    }

    pub fn tab_count(&self) -> usize {
        self.tabs.len()
    }

    fn allocate_anonymous_tab(
        &mut self,
        user_scope: &str,
        rolling_hashes: Vec<String>,
        diff_kind: &'static str,
    ) -> RouteDecision {
        let sid = format!("sess_{}", Uuid::new_v4().simple());
        let tid = format!("tab_{}", Uuid::new_v4().simple());
        self.tabs.insert(
            tid.clone(),
            SessionTabRecord {
                tab_id: tid.clone(),
                gateway_session_id: sid.clone(),
                user_scope: user_scope.to_string(),
                route_key: None,
                rolling_hashes,
                status: TabStatus::Busy,
                turn_count: 0,
                est_tokens: 0,
            },
        );
        RouteDecision::NewTab {
            gateway_session_id: sid,
            tab_id: tid,
            diff_kind,
        }
    }
}
