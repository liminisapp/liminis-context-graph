//! Consolidated integration-test binary (ADR-0945). One module per former
//! `tests/<name>.rs`; see CONTRIBUTING.md for what must stay standalone.

// Shared with the standalone targets in `tests/*.rs`, which declare it themselves.
mod anthropic_gateway_startup;
mod chunk_deadline_join;
mod chunk_disconnect;
mod clean_shutdown;
#[path = "../common/mod.rs"]
mod common;
mod detached_batch_disconnect;
mod document_max_bytes_env;
mod eager_index_build;
mod embedder_auth;
mod embedder_degraded_mcp;
mod episode_origin_mcp;
mod extractor_optional;
mod frozen_log_recovery;
mod knowledge_lint_mcp;
mod lbug_tuning_env;
mod mcp_attached;
mod mcp_clean_shutdown;
mod mcp_multistream_e2e;
mod mcp_per_group_ontology_e2e;
mod mcp_progress;
mod mcp_stdio;
mod migration_binary;
mod move_document_mcp;
mod replay_embed_retry_env;
mod request_limits_env;
mod request_line_limit;
mod search_min_score_env;
mod tcp_listener;
mod test_providers;
mod writable_groups;
