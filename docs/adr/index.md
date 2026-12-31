---
layout: default
title: ADR Index
---

# Architecture Decision Records

**These are historical decision records, not current-state documentation.** Each ADR captures
the reasoning behind a decision at the time it was made and is never edited to reflect later
changes — some entries below are explicitly marked `_(superseded)_`, and others (e.g. ADR-0025's
lazy index build, later revisited by ADR-0034/ADR-0036's eager build) describe behavior the
codebase has since moved past without the ADR text itself being marked. For what the system
does *today*, use the reference pages linked from the [documentation home](../) —
[Operations](../operations.md), [Configuration](../configuration.md), and
[IPC & MCP Reference](../ipc-mcp-reference.md) — and treat an ADR as the record of *why*, not a
live description of *what*.

Numbers are project-local and immutable once assigned. See [ADR-0001](0001-record-architecture-decisions.md) for the format.

**From 2026-07-30, a new ADR takes the number of the GitHub issue that motivated it** — [`0283-name-index-scan-fallback-for-endpoint-authority.md`](0283-name-index-scan-fallback-for-endpoint-authority.md), from issue #283, is the first — matching the `specs/<issue_number>-<slug>/` convention and for the same reason: a shared sequential counter is claimed at branch time, so two issues in flight always claim the same number. `0001`–`0052` predate this and keep their sequential numbers — **the gap between `0052` and the first issue-numbered ADR is expected, not missing history.** See CLAUDE.md for the full rule.

| ADR | Title | Date |
|-----|-------|------|
| [0001](0001-record-architecture-decisions.md) | Record Architecture Decisions | 2026-05-19 |
| [0002](0002-reader-writer-split.md) | Reader/Writer Split via `tokio::sync::RwLock` | 2026-05-19 |
| [0003](0003-arcswap-db-hot-swap.md) | `ArcSwap<Db>` for Live Database Replacement in `clear_all` | 2026-05-22 |
| [0004](0004-classify-entities-trait.md) | Add `classify_entities` to the `Extractor` trait |  |
| [0005](0005-streaming-ipc-progress-framing.md) | Streaming IPC Progress Framing via `_progress_token` | 2026-05-22 |
| [0006](0006-embedder-http-contract.md) | HTTP Embedding Sidecar Contract | 2026-05-22 |
| [0007](0007-relates-to-two-hop-traversal.md) | Two-Hop RELATES_TO Traversal as Canonical Read Pattern | 2026-05-22 |
| [0008](0008-context-graph-multi-connection-pool.md) | Named Multi-Connection Pool for ContextGraphSocketClient | 2026-05-22 |
| [0009](0009-degraded-mode-startup-recovery.md) | Degraded-Mode Startup and In-Process Recovery | 2026-05-24 |
| [0010](0010-tool-use-extraction.md) | Migrate do_extract to tool_use structured output | 2026-05-24 |
| [0011](0011-auto-heal-write-lock-acquisition.md) | Auto-Heal Write-Lock Acquisition from Search Handlers | 2026-05-24 |
| [0012](0012-edge-episode-via-entity-traversal.md) | Edge-to-Episode Associations via Either-Endpoint Entity Traversal | 2026-05-25 |
| [0013](0013-cancellation-token-shutdown.md) | CancellationToken as the Single Shutdown Signal on AppState | 2026-05-25 |
| [0014](0014-ontology-extractor-trait-parameter.md) | Pass `Option<&Ontology>` as a call-time parameter to `Extractor::extract` | 2026-05-25 |
| [0015](0015-wal-drain-and-flush-pattern.md) | WAL Drain-and-Flush Pattern for Production Write Handlers | 2026-05-25 |
| [0016](0016-oai-embedding-contract-uds-transport.md) | OpenAI-compatible embedding contract over UDS; hyper for UDS transport | 2026-05-25 |
| [0017](0017-replace-process-exit-with-normal-return.md) | Replace `std::process::exit(0)` with Normal Return in async main | 2026-05-25 |
| [0018](0018-ontology-hash-sidecar.md) | Ontology Hash Sidecar for Drift Detection | 2026-05-26 |
| [0019](0019-workspace-migration-resume-vs-schism.md) | Workspace Migration Partial-Resume vs. Schism Marker | 2026-05-26 |
| [0020](0020-ipc-collection-envelope-contract.md) | IPC Collection Response Envelope Contract | 2026-05-26 |
| [0021](0021-cargo-dist-build-setup-env-injection.md) | Inject `LBUG_BUILD_FROM_SOURCE` via cargo-dist `github-build-setup` | 2026-06-01 |
| [0022](0022-lbug-cypher-escaping-convention.md) | lbug Cypher Escaping Convention — Backslash, Not SQL Doubling _(superseded)_ | 2026-06-12 |
| [0023](0023-legacy-wal-translation-module.md) | Legacy-WAL Translation Layer — Cypher-text/Param-shape vs. Param-value Module Split | 2026-06-15 |
| [0024](0024-bound-parameter-db-access.md) | Bound-Parameter DB Access — Retire Cypher String Interpolation | 2026-06-15 |
| [0025](0025-auto-heal-index-build.md) | Auto-Heal Index Build and Bulk-Load Reload Pattern | 2026-06-17 |
| [0026](0026-episode-cursor-wal-resume.md) | Episode-Cursor WAL Resume for Checkpoint Recovery | 2026-06-18 |
| [0027](0027-autonomous-wal-startup-recovery.md) | Autonomous WAL-Corruption Self-Recovery on Startup | 2026-06-18 |
| [0028](0028-db-wal-dump-compaction.md) | DB→WAL Dump / Compaction Pattern | 2026-06-22 |
| [0029](0029-name-first-entity-resolution.md) | Name-First Entity Resolution in add_episode Phase B | 2026-06-22 |
| [0030](0030-batched-write-lock-for-long-running-passes.md) | Batched Write-Lock Acquisition for Long-Running Passes | 2026-06-22 |
| [0031](0031-orphaned-direct-rels-after-noise-deletion.md) | Orphaned Direct RELATES_TO Rels After Noise Edge Deletion _(superseded)_ | 2026-06-22 |
| [0032](0032-ontology-parent-edges-conditional-hash-segment.md) | Ontology `parent_edges:` segment conditionally included in content hash | 2026-06-23 |
| [0033](0033-noise-edges-reclassified-not-deleted.md) | Noise Edges Are Reclassified to UNCLASSIFIED, Not Deleted | 2026-06-23 |
| [0034](0034-observable-index-build-outcome.md) | Observable Index-Build Outcome — Fixing ADR-0025's Dead-Code Failure Path | 2026-07-16 |
| [0035](0035-mcp-stdio-transport.md) | MCP-over-stdio Transport Architecture | 2026-07-21 |
| [0036](0036-eager-index-build-at-startup.md) | Eager HNSW/FTS Index Build at Startup + Dedup-Path Auto-Heal | 2026-07-24 |
| [0037](0037-relation-classification-abstention-writes-unclassified.md) | Relation Classification Has No Open-Ended Mode and Abstention Writes `UNCLASSIFIED` | 2026-07-25 |
| [0038](0038-in-process-name-index.md) | In-Process NameIndex Accelerator for Entity Name Lookup | 2026-07-25 |
| [0039](0039-uds-embedder-connection-pooling.md) | UDS Embedder Connection Pooling | 2026-07-25 |
| [0040](0040-attached-mode-reconnect-retry-boundary.md) | Attached-Mode Reconnect — Retry Only Write-Time Failures | 2026-07-25 |
| [0041](0041-local-openai-compatible-extraction-adapter.md) | Local/OpenAI-Compatible Extraction Adapter | 2026-07-25 |
| [0042](0042-oai-extractor-uds-connection-pooling.md) | OaiExtractor UDS Connection Pooling | 2026-07-25 |
| [0043](0043-wal-replay-seq-ordering-and-noop-accounting.md) | WAL Replay — Seq-Based File Ordering and MATCH-Write No-Op Accounting | 2026-07-25 |
| [0044](0044-llm-cassette-record-replay-seam.md) | LLM Cassette Record/Replay Seam | 2026-07-26 |
| [0045](0045-wal-replay-prepared-statement-cache-scope.md) | WAL Replay Prepared-Statement Cache — LRU-1 Scope and Deferred Connection Recycling | 2026-07-26 |
| [0046](0046-wal-replay-failure-dedup-and-rebuild-idempotency.md) | WAL Replay — Deduplicated Failure Samples and Fail-Fast Rebuild Idempotency | 2026-07-26 |
| [0047](0047-wal-replay-transaction-boundaries.md) | WAL Replay Transaction Boundaries — Batch-Aligned, Not Chunk-Aligned | 2026-07-26 |
| [0048](0048-rust-extraction-quality-eval-harness.md) | Rust Extraction-Quality Eval Harness — Architecture and Judge Design | 2026-07-26 |
| [0049](0049-bare-path-ontology-loader-and-cli-mode-override.md) | Bare-Path Ontology Loader and CLI Mode-Override Precedence | 2026-07-27 |
| [0050](0050-blind-pairwise-judging.md) | Blind Pairwise Judging for the Extraction-Quality Eval Harness | 2026-07-27 |
| [0051](0051-edge-endpoint-salvage-and-deferred-drop.md) | Edge Endpoint Salvage and Deferred Drop Decision | 2026-07-29 |
| [0052](0052-lcg-eval-dry-run-shares-the-real-run-resolution-path.md) | `lcg-eval --dry-run` Shares the Real Run's Resolution Path | 2026-07-29 |
| [0221](0221-secondary-art-index-for-entity-name-lookup.md) | Secondary ART Index for Entity Name Lookup (Replaces In-Process NameIndex) | 2026-08-23 |
| [0283](0283-name-index-scan-fallback-for-endpoint-authority.md) | Bounded Scan Fallback and Trust State for NameIndex Endpoint Resolution | 2026-07-30 |
| [0291](0291-native-art-index-for-episodic-lookups.md) | Native ART Indexes for Episodic `name` and `doc_id` Lookups | 2026-11-15 |
| [0292](0292-chunk-ingest-never-supersedes-unattributed-episodes.md) | Chunk Ingest Never Supersedes Episodes It Cannot Attribute To Itself | 2026-11-16 |
| [0293](0293-request-line-limit-and-chunk-cap.md) | Request Line Limit and `chunk_text` Cap | 2026-11-25 |
| [0295](0295-github-pages-documentation-site.md) | GitHub Pages Documentation Site | 2026-08-02 |
| [0298](0298-ci-failure-notification.md) | CI Failure Notification for Non-Gating Workflows | 2026-07-30 |
| [0306](0306-extraction-failure-sidecar-and-truncation-visibility.md) | Extraction-Failure Sidecar and Truncation Visibility | 2026-08-01 |
| [0307](0307-token-budget-policy-and-edge-exhaustion-semantics.md) | Token-Budget Policy and Edge Budget-Exhaustion Semantics | 2026-08-01 |
| [0310](0310-strict-mode-reclassifies-not-drops.md) | Strict-Mode Relation-Type Filtering Reclassifies, Never Drops | 2026-08-02 |
| [0312](0312-entity-strict-mode-reclassifies-not-drops.md) | Strict-Mode Entity-Type Filtering Reclassifies, Never Drops | 2026-08-02 |
| [0314](0314-missing-summary-salvage-and-schema-invalid-classification.md) | Missing-Summary Salvage and `schema_invalid` Classification | 2026-08-02 |
| [0316](0316-bench-target-per-criterion-group.md) | One `[[bench]]` Target Per `criterion_group!` | 2026-08-02 |
| [0322](0322-ci-docs-only-fast-path.md) | CI Docs-Only Fast Path via Job-Level Skip | 2026-08-02 |
| [0325](0325-knowledge-status-open-db-not-queryable.md) | `knowledge_status` Reports "Open But Not Queryable" as a Second Degraded State | 2026-08-02 |
| [0328](0328-real-corpus-e2e-on-pr-path.md) | Run `real-corpus-e2e` on the PR Path as a Non-Required Check | 2026-08-03 |
| [0331](0331-lazy-extraction-provider-validation.md) | Validate the Extraction Provider on First Use, Not at Startup | 2026-08-03 |
| [0341](0341-build-release-artifacts-once.md) | Build Release Artifacts Once and Share Across the Test and E2E Jobs | 2026-08-04 |
| [0342](0342-salvage-malformed-extraction-items.md) | Per-Item Salvage of Malformed Extraction Items | 2026-08-04 |
| [0346](0346-anthropic-gateway-endpoint-and-auth.md) | Configurable Endpoint and Auth for the Anthropic Extraction Provider | 2026-11-15 |
| [0347](0347-reject-semantically-empty-required-fields-during-salvage.md) | Reject Semantically-Empty Required Fields During Item Salvage | 2026-08-13 |
| [0353](0353-persist-and-expose-applied-wal-seq.md) | Persist and Expose an Applied WAL Sequence in `knowledge_status` | 2026-08-05 |
| [0361](0361-group-scoped-purge.md) | Group-Scoped Complete Purge | 2026-08-12 |
| [0365](0365-wal-checkpoints-directory-per-name-store.md) | WAL Checkpoints — Directory-Per-Name, Generation-Numbered Exclusive-Create Store | 2026-08-09 |
| [0368](0368-group-scoped-edge-dedup-in-merge.md) | Duplicate-Edge Detection During Merge Scopes by the Edge's Own `group_id`, Not the Merge's | 2026-08-11 |
| [0369](0369-resolvable-cross-group-pointers.md) | Resolvable Semantic Pointers for Cross-Group Edges | 2026-08-11 |
| [0371](0371-merge-never-writes-foreign-group-data.md) | Merge Skips Foreign-Group Edges Entirely; `merged_into` Forwarding Closes the Rename Gap | 2026-08-12 |
| [0375](0375-wal-max-seq-bounds-manifest.md) | WAL Seq Bounds Manifest | 2026-08-12 |
| [0378](0378-multi-stream-wal-per-group-directory.md) | Multi-Stream WAL — One WAL Directory Per Group | 2026-08-13 |
| [0379](0379-direct-assertion-conventions.md) | Direct Assertion API Conventions | 2026-08-12 |
| [0385](0385-per-group-mutation-attribution-for-multi-group-writers.md) | Per-Group Mutation Attribution for `delete_by_group` and `rebind_pointers` | 2026-08-13 |
| [0387](0387-wal-stream-generation-identity.md) | WAL Stream Generation Identity | 2026-08-13 |
| [0392](0392-rebind-pointers-staleness-gate-binding-state.md) | `rebind_pointers`'s Staleness Gate Keys on Binding State, Not Only Position | 2026-08-15 |
| [0398](0398-openssl-linkage-for-release-artifacts.md) | Link OpenSSL Statically So Release Artifacts Stay Self-Contained | 2026-08-15 |
| [0402](0402-per-group-attribution-for-multi-group-episode-deletes.md) | Per-Group Mutation Attribution for Multi-Group Episode Deletes | 2026-09-01 |
| [0414](0414-wal-generation-unknown-refuses-replay.md) | Unknown-Generation Streams Refuse to Advance, Not Warn | 2026-08-16 |
| [0430](0430-ci-tee-pipefail.md) | Workflow-Level `shell: bash` to Restore `pipefail` for `\| tee` Steps | 2026-08-17 |
| [0440](0440-recompute-embeddings-on-wal-replay.md) | Recompute Embeddings on WAL Replay, With a Sync Bridge and a Two-Mechanism Identity Split | 2026-08-19 |
| [0445](0445-embedder-batch-api.md) | Embedder Batch API — Wire-Level Batching, Index-Ordered Reassembly, Chunk-Size Knob | 2026-08-23 |
| [0446](0446-per-group-ontology-resolution.md) | Per-Group Ontology Resolution | 2026-08-20 |
| [0451](0451-per-group-ontology-drift-cache-and-clear-scope.md) | Per-Group Ontology Drift — Cache Placement and Clear Scope | 2026-08-23 |
| [0470](0470-entity-summary-embedding.md) | Entity Summary Embedding for Semantic Search | 2026-08-22 |
| [0477](0477-tag-based-versioned-docs-publishing.md) | Tag-Based, Versioned Docs Publishing via a `gh-pages` Accumulator Branch | 2026-08-23 |
| [0486](0486-batch-wal-replay-embedding-recompute.md) | Batch WAL-Replay Embedding Recompute — An Independent, Unaligned Window Upstream of the Cypher Batch | 2026-09-01 |
| [0495](0495-resolve-ontology-insert-if-absent.md) | Close the `resolve_ontology` Stale-Drift-Insert Race via Insert-If-Absent | 2026-09-01 |
| [0497](0497-embedder-http-bearer-auth.md) | Bearer-Token Authentication for the Embedder HTTP Transport | 2026-08-25 |
| [0499](0499-embedder-unreachable-retry-and-mcp-stdio-degrade.md) | Bounded Embedder-Probe Retry and Degrade-Without-Opening-DB for Standalone `--mcp-stdio` | 2026-08-25 |
| [0500](0500-unified-pre-bootstrap-signal-handling.md) | Unified Pre-Bootstrap Signal Handling Across All `CliMode`s | 2026-08-25 |
| [0502](0502-pin-explicit-macos-runner-for-swift-sidecar-ci.md) | Pin an Explicit `macos-26` Runner for Swift Sidecar CI, Not Yet a Required Check | 2026-08-25 |
| [0503](0503-swift-sidecar-source-of-truth.md) | `liminis-context-graph` Is the Sole Source of Truth for the Swift Sidecar | 2026-08-25 |
| [0510](0510-oaiembedder-http-timeouts.md) | Bounded Request/Connect Timeouts for `OaiEmbedder`'s HTTP Transport | 2026-09-01 |
| [0526](0526-vectors-are-a-local-cache.md) | Vectors Are a Local Cache — Stop Writing Them to the WAL, Ignore Them on Replay | 2026-09-01 |
| [0528](0528-episodic-attributes.md) | Structured Attributes on Episodes (`Episodic.attributes`) | 2026-09-02 |
| [0541](0541-uds-embedder-transport-timeouts.md) | Bounded Timeouts for `OaiEmbedder`'s UDS Transport | 2026-09-05 |
| [0543](0543-narrow-write-lock-around-embedder-round-trip.md) | Narrow `state.write_lock`'s Critical Section Around the Embedder Round Trip | 2026-09-05 |
| [0550](0550-openssl-dynamic-linkage-via-rpath.md) | Link OpenSSL Dynamically, Resolved Through `@rpath` on macOS | 2026-09-03 |
| [0559](0559-bundle-lbug-extensions.md) | Bundle lbug vector/fts extensions so startup never downloads from the CDN | 2026-09-05 |
| [0575](0575-lazy-connect-for-attached-mcp-stdio.md) | Lazy-Dial the Attached `--connect` Socket by Default, With `--connect-eager` Opt-Out | 2026-09-09 |
| [0577](0577-strip-wal-embeddings.md) | `knowledge_strip_wal_embeddings` — Two-Pass In-Place Stripping of Pre-0.14 WAL Vectors | 2026-09-09 |
| [0581](0581-windows-static-openssl.md) | Link OpenSSL Statically on Windows | 2026-09-15 |
| [0593](0593-pin-lbug-extension-bytes.md) | Pin lbug extension bytes; treat embedded version strings as a diagnostic, not an oracle | 2026-09-16 |
| [0615](0615-kind-scoped-entity-identity.md) | Kind-Scoped Entity Identity — `Entity.kind` and `lookup_key = group_id ␟ kind ␟ name` | 2026-09-29 |
| [0616](0616-ontology-driven-kind-assignment.md) | Ontology-Driven Kind Assignment — identity-bearing entity types during extraction | 2026-09-29 |
| [0627](0627-per-group-ontology-reload.md) | Per-Group Ontology Reload Without a Restart — `knowledge_reload_ontology` | 2026-09-30 |
| [0637](0637-extract-false-assert-only-types.md) | Assert-Only Ontology Types — `extract: false` excludes a type from the LLM extractor | 2026-09-30 |
| [0628](0628-health-check-busy-state.md) | `health_check` Reports `busy` Instead of Blocking Behind `write_lock` | 2026-09-29 |
| [0629](0629-find-search-evidence-and-similarity-floor.md) | Search Evidence and a `min_similarity` Floor for `find_entities` / `find_relationships` | 2026-09-30 |
| [0639](0639-post-merge-release-packaging-verification.md) | Verify Release Packaging Post-Merge on `main`, Not on Every PR Push | 2026-09-30 |
| [0640](0640-ci-cheap-checks-first-and-fail-fast.md) | CI Cheap-Checks-First Pre-Gate and Run-Wide Fail-Fast | 2026-09-30 |
| [0649](0649-fts-index-rebuild-on-lbug-version-change.md) | Rebuild FTS Indexes When the Building lbug Version Changes | 2026-10-01 |
| [0650](0650-identifier-mismatch-veto-for-extraction-dedup.md) | Identifier-Mismatch Veto for Extraction-Time Entity Dedup | 2026-10-01 |
| [0651](0651-merge-consolidates-summaries-and-refreshes-embedding.md) | Entity Merge Consolidates Summaries and Always Re-embeds `summary_embedding` | 2026-10-01 |
| [0652](0652-llm-verified-extraction-dedup-via-extractor.md) | LLM-Verified Extraction Dedup via the Configured Extractor | 2026-10-01 |
| [0666](0666-exact-graph-match-and-uuid-self-loop-guard.md) | Exact Graph Match Before Salvage, UUID-Level Self-Loop Guard, Short-Code Veto | 2026-10-02 |
| [0667](0667-read-path-paging-cursor-and-status-label.md) | Read-Path Paging Cursor, Projection, All-Groups Episode Default and Status Label | 2026-10-01 |
| [0673](0673-ingest-time-separate-from-event-time.md) | Ingest Time Is Stored Separately From Event Time (`ingested_at`) | 2026-10-03 |
| [0690](0690-prefetch-and-cache-prebuilt-liblbug-for-release.md) | Prefetch and Cache the Pinned Prebuilt liblbug for Release Builds | 2026-10-18 |
| [0705](0705-belief-time-separate-from-validity.md) | Belief Time Is Separate From Validity — Corrections Supersede Episodes | 2026-10-26 |
| [0706](0706-correction-diff-and-affected-work-reads.md) | Correction Reads — What a Correction Changed, and What Was Written While the Old Belief Held | 2026-10-26 |
| [0707](0707-document-supersession.md) | Document Supersession — A New Document Explicitly Replaces an Old One | 2026-10-26 |
| [0725](0725-release-plan-output-guard.md) | Fail a Tag Release Run When the Plan Output Is Lost (`verify-plan`) | 2026-11-15 |
| [0737](0737-configurable-lbug-tuning-strict-env.md) | Configurable lbug Tuning via Strictly-Parsed Environment Variables | 2026-11-13 |
| [0741](0741-post-rebuild-pointer-repair-and-hopless-demotion.md) | Rebuild Order Must Not Matter for Cross-Group Pointers — Demote Hop-less, Rebind After Every Rebuild | 2026-11-13 |
| [0742](0742-per-group-write-allow-list.md) | Per-Group Write Allow-List (`--writable-groups`) Enforced in the Daemon | 2026-11-13 |
| [0752](0752-episode-origin-and-corroboration.md) | Episode Origin — Derived Content Cites But Never Corroborates | 2026-11-15 |
| [0754](0754-retrieval-eval-architecture.md) | Retrieval-Quality Eval Architecture — Service-Spawn Driver, qmd Baseline, Metric Definitions | 2026-11-15 |
| [0755](0755-knowledge-lint-deterministic-health.md) | `knowledge_lint` — A Deterministic, LLM-Free Notebook Health Report | 2026-11-15 |
| [0776](0776-kind-aware-identity-set-check.md) | Kind-Aware D1 Identity-Set Check and Stamp Restore from the WAL Sidecar | 2026-11-16 |
| [0778](0778-lazy-stamp-restore-and-data-check-when-stamp-absent.md) | Lazy Stamp Restore and Stored-Kind Check When the D1 Stamp Is Absent | 2026-11-17 |
| [0785](0785-document-mode-revisions-and-commit-boundary.md) | Document Mode — Server-Side Chunking, Revision Diff and a Data Commit Boundary | 2026-11-18 |
| [0788](0788-retrieval-corpus-v2-and-bootstrap-reporting.md) | Retrieval Corpus v2 and Bootstrap Reporting — a Generated, Origin-Aware Fixture and Intervals That Label Noise | 2026-11-18 |
| [0789](0789-hybrid-passage-search-rrf-top-rank-bonus.md) | Hybrid Passage Search — BM25 + Vector with Weighted RRF and Belief-Aware Ranking | 2026-11-18 |
| [0790](0790-embedder-roles-and-instruction-profiles.md) | Embedder Roles and Instruction Profiles | 2026-11-18 |
| [0796](0796-passage-rerank-and-query-expansion.md) | Passage Rerank and Query Expansion — Two Opt-in Stages, a Belief-Aware Blend, and an Honest Evidence Gap | 2026-11-18 |
| [0802](0802-caller-supplied-query-variants-weighted-rrf.md) | Caller-Supplied Query Variants, Fused with Weighted RRF | 2026-11-18 |
| [0806](0806-belief-aware-passage-ranking-default.md) | Belief-Aware Passage Ranking Is the Default | 2026-11-19 |
| [0808](0808-replay-embed-retry-and-zero-vector-record.md) | Replay Embedding Recompute — Bounded Retry, Window Splitting and a Durable Zero-Vector Record | 2026-11-19 |
| [0809](0809-reembed-missing-zero-vectors.md) | `knowledge_reembed_missing` — Repair Zero-Vector Embeddings Across All Kinds | 2026-11-21 |
| [0812](0812-search-min-score-env-default.md) | Operator-Configurable Default `min_score` for Passage Search | 2026-11-19 |
| [0816](0816-ontology-edge-direction-check-and-repair.md) | Ontology Edge Direction — Define, Validate and Repair | 2026-11-21 |
| [0819](0819-graph-integrity-eval.md) | `lcg-eval graph-integrity`: Deterministic Graph Scoring Over a Copied DB | 2026-11-21 |
| [0820](0820-caller-plans-walk-no-lcg-llm.md) | Caller-Planned Typed Walk: LCG Makes No LLM Call | 2026-11-21 |
| [0821](0821-graph-qa-eval-and-kept-workspaces.md) | `lcg-eval graph-qa`, Ontology Ingest and Kept Workspaces | 2026-11-21 |
| [0823](0823-literal-object-edges-as-self-loops.md) | Literal-Object Edges as Self-Loops Under an Ontology | 2026-11-21 |
| [0824](0824-own-source-id-entity-filter.md) | Drop Extracted Entities Named After the Episode's Own Source ID or a Cited Note ID | 2026-11-21 |
| [0828](0828-superseded-episode-retention.md) | Retention of Superseded Episodes — Measured Cost, Consumers, and a Decision Not to Prune Yet | 2026-11-22 |
| [0851](0851-test-providers-mode.md) | Test-Providers Mode: Built-in Deterministic Embedder and Fact-Line Extractor | 2026-11-21 |
| [0852](0852-published-response-json-schemas.md) | Published JSON Schemas for Response Shapes, Validated in lcg CI | 2026-11-22 |
| [0853](0853-episode-source-identity-and-exact-source-matching.md) | Episode Source Identity and Exact Source Matching | 2026-11-21 |
| [0854](0854-knowledge-capabilities-protocol-version-and-feature-registry.md) | `knowledge_capabilities` — Protocol Version, Feature Registry and a Self-Describing Socket | 2026-11-21 |
| [0855](0855-health-check-ready-for-reads.md) | `health_check` Gains `ready_for_reads`; Documents `ok` / `healthy` / `ready_for_reads` Semantics | 2026-11-21 |
| [0857](0857-find-entities-episode-provenance.md) | `find_entities` Episode Provenance and a `uuids` Filter on `get_episodes` | 2026-11-22 |
| [0858](0858-unchanged-chunk-resubmission-noop.md) | `knowledge_process_chunk` No-Ops on an Identical Resubmission | 2026-11-21 |
| [0859](0859-retire-document-and-orphan-reporting.md) | `knowledge_retire_document`, and Hard Deletes Report (Optionally Prune) Orphaned Entities | 2026-11-23 |
| [0861](0861-process-chunk-progress-and-cancel-on-disconnect.md) | `process_chunk` Progress and Cancel-on-Disconnect Before Commit; Documented Per-connection Concurrency | 2026-11-23 |
| [0862](0862-document-max-bytes-strict-2mib-default.md) | `process_document` Size Cap — 2 MiB Default, Strict `LCG_DOCUMENT_MAX_BYTES` | 2026-11-23 |
| [0862](0862-minimal-client-profile-compatibility.md) | The Minimal Client Profile and Its Compatibility Guarantee | 2026-11-23 |
| [0872](0872-retrieval-run-comparability.md) | `lcg-eval retrieval` Run Comparability: Input Digests, Hard/Soft Inputs, `--compare` | 2026-11-22 |
| [0880](0880-restatement-aware-corroboration.md) | Restatement-Aware Corroboration — Independent Sources, Not Documents | 2026-11-22 |
| [0881](0881-eval-verifies-service-reported-ontology.md) | `lcg-eval` Verifies and Reports the Service-Reported Ontology | 2026-11-22 |
| [0882](0882-dump-mentions-endpoint-keyed-uuidless.md) | `knowledge_dump_wal` Dumps uuid-less MENTIONS Edges, Keyed on `(episode, entity, group_id)` | 2026-11-22 |
| [0884](0884-status-episode-breakdown-opt-in.md) | `knowledge_status` Opt-in Per-group Episode Breakdown | 2026-11-22 |
| [0900](0900-ingest-concurrency-connection-pool-and-cassette-rule.md) | `lcg-eval` Ingest Concurrency — a Connection Pool, Ordered Folding, and the Cassette Rule | 2026-11-23 |
| [0903](0903-move-document-rekey.md) | Move a document by re-keying its episodes, not re-extracting | 2026-11-23 |
| [0904](0904-changelog-fragments-and-generated-llms-full.md) | Changelog Fragments, and `llms-full.txt` Generated at Publish Time | 2026-11-23 |
| [0907](0907-graph-gold-skeleton-plus-prose-overlay.md) | Graph-Question Gold Is the Skeleton Plus a Prose Overlay; Optional Answers Are Score-Neutral | 2026-11-23 |
| [0914](0914-process-deadline-and-inflight-join.md) | `process_chunk` / `process_document` Deadline (`deadline_ms`), and Joining a Duplicate In-flight Resubmit | 2026-11-25 |
| [0914](0914-declined-pipelining-on-one-connection.md) | Pipelining Several Requests on One Connection — Declined | 2026-11-25 |
| [0915](0915-graph-qa-one-to-one-answer-matching.md) | graph-qa Scores Match Answers to Gold One to One, on Whole Tokens (Scorer v2) | 2026-12-07 |
| [0930](0930-bump-lbug-0-24-1-audit.md) | Bump lbug 0.21.2 → 0.24.1: Audit of Upstream Changes and Decisions | 2026-11-27 |
| [0936](0936-classify-truncation-recovery.md) | Classification Truncation Recovery and Per-Batch Failure Isolation | 2026-11-29 |
| [0937](0937-publish-params-and-result-schemas-for-every-method.md) | Params, Result and Progress-Frame Schemas for Every Method; Unknown-Param Reporting; Method-Not-Found Before the Degraded Guard | 2026-11-30 |
| [0945](0945-consolidated-integration-test-binaries.md) | Consolidated Integration-Test Binaries (one `it` binary per crate) | 2026-11-30 |
| [0950](0950-literal-object-repoint-and-flag.md) | Re-point or Flag Literal-Object Self-Loops That Name Another Entity | 2026-11-30 |
| [0957](0957-group-statement-collapse.md) | Collapse or Flag Group-Statement Cliques at Commit | 2026-11-30 |
| [0958](0958-short-name-resolution.md) | Resolve a First-Name Mention to the One Full-Name Entity of the Same Type in the Same Episode | 2026-11-30 |
| [0959](0959-entity-aliases.md) | Entity Aliases — Stored on the Entity, Recorded Only Deliberately, Matched in the Exact-Match Step | 2026-12-01 |
| [0961](0961-prompt-caching-all-models-stable-edge-tool.md) | Prompt Caching for Every Anthropic Model; Stable Edge Tool Behind an Opt-in Switch | 2026-11-30 |
| [0970](0970-recreate-rewrites-drift-records.md) | Recreate Rewrites the Ontology Drift Records | 2026-12-01 |
| [0973](0973-document-scoped-short-name-resolution.md) | Document-Scoped Short-Name Resolution as a Phase B Decision | 2026-12-01 |
| [0991](0991-short-call-effort-and-cap-for-thinking-models.md) | Short-Answer Calls — Low Effort and a Thinking-Sized Cap on Claude 5-Family Models | 2026-12-01 |
| [0998](0998-resume-partial-document-ingest.md) | Resuming a Partial Document Ingest — Adopt Matching Pending Units, Reclaim the Rest at Commit | 2026-12-02 |
| [1005](1005-commit-time-exact-name-re-resolution.md) | Re-resolve New Entities Under the Write Lock at Commit (amends ADR-0029) | 2026-12-02 |
| [1006](1006-ordered-extraction-pipeline.md) | Parallel Extraction With In-Order Commit — Within a Document and Across a Batch | 2026-12-02 |
| [1012](1012-concurrent-consolidation-of-distinct-entities.md) | Concurrent Summary Consolidation of Distinct Entities Within a Unit | 2026-12-03 |
| [1015](1015-shared-transient-retry-for-extractor-backends.md) | One Transient-Failure Retry Policy for Every Extractor Backend | 2026-12-03 |
| [1021](1021-one-feature-set-for-release-and-test-builds.md) | One Feature Set for the Release and Test Builds, and Post-Test Checks in Parallel | 2026-12-07 |
| [1026](1026-docs-ci-offbase-links-and-doc-reading-tests.md) | Docs CI: Off-Base Links Fail, and Files Rust Reads at Compile Time Are Code-Relevant | 2026-12-07 |
| [1031](1031-key-based-cassette-coverage-guard.md) | Key-Based Cassette Coverage Guard and an Unjudged Reference | 2026-12-07 |
| [1033](1033-lean-edge-and-entity-reads.md) | Lean Edge and Entity Reads: Opt-In Endpoint Mentions, Capped Entity Mentions, `fields` | 2026-12-04 |
| [1034](1034-read-paging-and-response-size-guard.md) | Read Paging and a Reply-Size Guard | 2026-12-05 |
| [1039](1039-detached-ingest-jobs.md) | Detached Ingest Jobs: `knowledge_process_batch` with `detach`, `knowledge_job_status`, `knowledge_job_cancel` | 2026-12-07 |
| [1041](1041-entity-context-read.md) | `knowledge_entity_context`: One LLM-Free Read of an Entity | 2026-12-07 |
| [1042](1042-opt-in-loopback-tcp-listener-token-auth.md) | Opt-in Loopback TCP Listener with Token Authentication | 2026-12-07 |
| [1054](1054-passage-search-excludes-superseded-by-default.md) | Passage Search Excludes Superseded Episodes by Default | 2026-12-08 |
| [1055](1055-document-mode-adopts-docless-chunk-rows.md) | Document Mode Adopts Doc-less Chunk-Mode Episodes by Source Identity | 2026-12-08 |
| [1080](1080-refuse-non-ascii-database-paths-on-windows.md) | Refuse a Non-ASCII Database Path on Windows | 2026-12-30 |
| [1087](1087-neutralise-old-extension-log-records.md) | Stop lbug's Log Replay Loading Another Version's Extensions | 2026-12-31 |
| [1088](1088-set-database-files-aside-and-recover-a-frozen-log-without-its-shadow.md) | Set Database Files Aside, Never Delete Them, and Recover a Frozen Log Without Its Shadow File | 2026-12-31 |

## Historical numbering

Before 2026-07, ADRs lived in two directories (`docs/adr/` numbered `0042`+ and a top-level
`adrs/` numbered from `0001`) with colliding, sometimes duplicated numbers. They were
consolidated into this directory under the single sequence above. Historical documents —
`specs/`, old issues/PRs, commit messages — may cite the old numbers; this table decodes them.
References to `ADR-035`/`ADR-042` prefixed with "the Liminis app's" refer to the parent
application's separate ADR index, not this one.

| Old (in `docs/adr/`) | New | | Old (in `adrs/`) | New |
|---|---|---|---|---|
| 0001 (meta) | 0001 | | 001 (wal-drain) | 0015 |
| 0042 | 0002 | | 0001 | 0012 |
| 0043 (arcswap) | 0003 | | 0002 | 0013 |
| 0043 (classify-entities) | 0004 | | 0003 | 0014 |
| 0043 (streaming-progress) | 0005 | | 0004 | 0018 |
| 0044 (embedder-http) | 0006 | | 0005 | 0019 |
| 0044 (two-hop) | 0007 | | 0006 | 0021 |
| 0045 | 0008 | | 0007 | 0022 |
| 0046 (degraded-mode) | 0009 | | 0008 | 0023 |
| 0046 (tool-use) | 0010 | | 0009 | 0024 |
| 0047 | 0011 | | 0047 | 0025 |
| 0048 | 0016 | | 0048 | 0027 |
| 0049 | 0017 | | 0049 | 0028 |
| 0050 | 0020 | | 0050 | 0029 |
| 0051 | 0026 | | 0051 | 0030 |
| | | | 0052 | 0031 |
| | | | 0053 | 0032 |
| | | | 0054 | 0033 |
