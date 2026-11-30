# Feature Specification: Reprocess runs survive truncated classification batches

**Feature Branch**: `fabrik/issue-936`
**Created**: 2026-11-29
**Status**: Specified
**Input**: User description: "reprocess_entity_types: classify batch truncated at max_tokens 512 aborts the whole run

`knowledge_reprocess_entity_types` throws away the whole run when a single classification batch gets cut off by `max_tokens`. Each classify call sends 50 entities with `max_tokens: 512`. When the model's JSON array reaches 512 tokens, it's cut off mid-array, `serde_json::from_str` fails, and the handler returns `{"success": false, "error": "Failed to reprocess entity types: <JSON EOF error>"}`. Every batch that already succeeded is discarded.

Seen in the wild (0.21.0): A Liminis app workspace with about 3,000 off-ontology entities ran `scope: off_ontology, dry_run: true`. About 57 classify calls succeeded, with outputs of 160–370 tokens each. The last call reported `output_tokens: 512` (cut off), and the run failed after 114 s with a JSON parse error. About $0.30 of Haiku calls were wasted. Retrying is likely to fail the same way. (The IPC call reports `success: true` because the failure is in the result payload.)

Where (as of v0.21.0 / main): `corrections.rs` `REPROCESS_BATCH_SIZE = 50`; `extractor.rs` Anthropic `do_classify_entities` with `"max_tokens": 512` (no `stop_reason` check, no retry with a larger limit); Anthropic relations classifier, same 512 limit; OpenAI-compatible relations and entities `send_chat(..., 512)`; `handlers.rs` `handle_reprocess_entity_types` returns `success: false` on the first batch `Err` and drops all accumulated results; `handle_reprocess_relation_types` has the same structure.

Fifty PascalCase type strings in a JSON array normally take about 200–400 tokens. Long or multi-token type names or any preamble text from the model push a batch over 512.

Suggested fix: (1) scale the token limit with the batch (e.g. `64 + 16 * batch_len`, capped by `resolve_max_tokens_ceiling()`), or use structured output; (2) check `stop_reason == "max_tokens"` and retry once with a larger limit, or split the batch in half, as regular extraction already does (`next_retry_max_tokens`); (3) fail one batch, not the whole run: mark its entities as unassigned (the empty string, which FR-010 already treats as "leave unchanged"), count them in a new `failed_count` / `failed_batches` field, and keep going; (4) apply the same to `classify_relations` and the OpenAI-compatible path; (5) minor: the token-usage line for classify calls is tagged `role: "extraction"`; something like `"classify"` would make cost attribution clearer.

Acceptance: a dry run over a scope larger than 3,000 entities finishes even when some batches hit the limit; a batch that's cut off is retried, or is reported in the result, and never discards other batches' results; there's a test using a cassette/stub classifier that returns a cut-off array for one batch; batches that succeed are never discarded (their assignments are kept and applied, or in a dry run reported, even if a later batch fails), and the same applies to `knowledge_reprocess_relation_types`; any scaled or retried `max_tokens` stays within `resolve_max_tokens_ceiling()`."

## Background

`knowledge_reprocess_entity_types` (spec #177) and `knowledge_reprocess_relation_types` (spec #175) classify graph entities or relations in fixed-size batches by calling an LLM and parsing a JSON array of assigned types. The classification call uses a small fixed output-token limit. For a batch of 50 items, the response normally fits, but long or multi-token type names, or any preamble from the model, can push it past the limit. The response is then cut off mid-array and fails to parse.

Today the first such failure aborts the whole run and discards every batch that had already succeeded. In a real workspace of about 3,000 off-ontology entities, roughly 57 batches succeeded over 114 seconds and about $0.30 of model calls, and then one truncated batch threw all of it away. Re-running is likely to hit the same truncation, so the operator cannot make progress. The IPC layer also reports the call as successful because the failure lives in the result payload, which makes the problem harder to notice.

Related existing behavior: an empty or out-of-list assignment for an entity already means "leave this entity unchanged" and is not an error (#177 FR-010). Regular episode extraction already recovers from truncation by retrying with a larger token limit.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Large reprocess run completes despite a truncated batch (Priority: P1)

An operator runs `knowledge_reprocess_entity_types` (dry run or real) over thousands of entities. One or more classification batches have output that would exceed the token limit. The run finishes, keeps the results of every batch that worked, and tells the operator which entities could not be classified.

**Why this priority**: This is the reported failure. Losing minutes of work and money on large runs makes the feature unusable at scale.

**Independent Test**: Run the entity reprocess with a stub classifier that returns a cut-off array for one batch and valid arrays for the rest. Check that the call returns, that every valid batch's assignments are in the plan (dry run) or applied (real run), and that the failed batch is reported.

**Acceptance Scenarios**:

1. **Given** a dry run over many batches where batch N returns a truncated array on every attempt, **When** the run finishes, **Then** the plan contains the assignments from all other batches, and the response reports the failed batch and the number of entities left unclassified.
2. **Given** a real (non-dry) run where batch N cannot be classified, **When** the run finishes, **Then** reclassifications from the successful batches are applied and WAL-durable, and entities in the failed batch are unchanged.
3. **Given** a batch whose first attempt is cut off but whose retry succeeds, **When** the run finishes, **Then** that batch's assignments are included, and the batch is not reported as failed.
4. **Given** all batches succeed on the first attempt, **When** the run finishes, **Then** the response has the same assignments as before this change, with failure counts of zero.

---

### User Story 2 - Fewer truncations in the first place (Priority: P2)

The output-token allowance for a classification call grows with the number of items in the batch, so a normal batch of long type names fits on the first attempt, and a cut-off response triggers a larger retry rather than a failure.

**Why this priority**: Reduces wasted calls and cost. The run-survival behavior (Story 1) already makes truncation non-fatal, so this is an efficiency improvement.

**Independent Test**: Inspect the token limit requested for batches of different sizes. Check that it grows with batch length, never exceeds the configured ceiling, and that a cut-off response triggers one retry with a larger (still capped) limit.

**Acceptance Scenarios**:

1. **Given** a batch of 50 items, **When** the classify call is made, **Then** the requested output-token limit is larger than the previous fixed 512 and does not exceed the configured maximum ceiling.
2. **Given** a response that reports it was stopped by the token limit, **When** the call is handled, **Then** it is retried with a larger limit that still does not exceed the ceiling, or the batch is split, instead of being parsed as-is.
3. **Given** a retry limit already at the ceiling, **When** the response is still cut off, **Then** no further larger request is made and the batch is treated as failed (Story 1).

---

### User Story 3 - Same resilience for relation reprocessing and every provider (Priority: P2)

`knowledge_reprocess_relation_types` and the OpenAI-compatible provider paths for entity and relation classification behave the same way as the Anthropic entity path.

**Why this priority**: The same defect exists in each of these code paths; fixing only one leaves the others open.

**Independent Test**: Repeat the Story 1 stub-classifier test against the relation reprocess handler and against the OpenAI-compatible classifier path.

**Acceptance Scenarios**:

1. **Given** a relation reprocess run where one batch is cut off on every attempt, **When** the run finishes, **Then** successful batches' results are kept and the failed batch is reported.
2. **Given** the OpenAI-compatible provider returns a truncated response (finish reason indicating length), **When** classification runs, **Then** it is handled the same way as in Stories 1 and 2.

---

### User Story 4 - Classification cost is attributed correctly (Priority: P3)

Token-usage records emitted by classification calls are labeled as classification, not extraction, so operators can separate the cost of reprocessing from the cost of ingest.

**Why this priority**: Observability only; no functional impact.

**Independent Test**: Run a classification call and check the emitted token-usage record's role.

**Acceptance Scenarios**:

1. **Given** a classification call completes, **When** its token-usage record is emitted, **Then** its role identifies it as classification rather than extraction.

---

### Edge Cases

- Every batch in a run fails: the run reports that nothing could be classified rather than presenting an empty result as a clean success.
- A batch returns a complete but shorter or longer array than the number of items sent: it is handled by the existing mismatch behavior and not as a new failure mode (unchanged by this issue).
- The model returns preamble text before a valid JSON array: parsing and retry behavior must not turn a recoverable response into a failed batch where it did before.
- The configured token ceiling is lower than the scaled limit: the ceiling wins.
- A dry run and a real run over the same data and the same truncation must report the same failed batches.
- A failed batch's entities are left exactly as they were (labels, relation types), so re-running the same scope later picks them up again.
- Truncation that falls on the last batch (as in the reported case) behaves the same as truncation in a middle batch.
- Non-truncation errors (network, auth, rate limit) in one batch: see Assumptions.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: The output-token limit for entity and relation classification calls MUST scale with the number of items in the batch rather than being fixed at 512, and for a full batch (`REPROCESS_BATCH_SIZE` items) MUST be greater than 512.
- **FR-002**: Any output-token limit used for a classification call, including scaled and retried limits, MUST NOT exceed the configured maximum-token ceiling (`resolve_max_tokens_ceiling()`).
- **FR-003**: When a classification response is reported as stopped by the output-token limit, the system MUST NOT attempt to parse it as a complete result. It MUST retry the batch once with a larger limit (within FR-002) or split the batch, and MUST treat the batch as failed if the retry is still cut off.
- **FR-004**: A batch that cannot be classified after FR-003 recovery, or whose response cannot be parsed, MUST be treated as failed for that batch only. Its items MUST be left unchanged (equivalent to the unassigned empty-string assignment already treated as "leave unchanged" by #177 FR-010), and the run MUST continue with the remaining batches.
- **FR-005**: Assignments from batches that succeeded MUST never be discarded because of a later batch's failure. In a real run they MUST be applied and WAL-durable; in a dry run they MUST appear in the plan.
- **FR-006**: The response of `knowledge_reprocess_entity_types` and `knowledge_reprocess_relation_types` MUST report failures: a count of items left unclassified because of failed batches (`failed_count`) and a count of failed batches (`failed_batches`), both present and zero when nothing failed. These fields are additive; existing response fields keep their meaning.
- **FR-007**: Items in failed batches MUST NOT be counted in `reclassified_count` or `would_reclassify_count`.
- **FR-008**: FR-001 to FR-007 MUST apply equally to `knowledge_reprocess_relation_types` (its handler and relation classifier).
- **FR-009**: FR-001 to FR-007 MUST apply equally to every classification provider path: the Anthropic path and the OpenAI-compatible path, for both entity and relation classification.
- **FR-010**: Token-usage records emitted by classification calls MUST carry a role that identifies them as classification, distinct from extraction.
- **FR-011**: Behavior of runs in which no batch is truncated or fails MUST be unchanged apart from the additive failure fields (FR-006) and the classification role label (FR-010): same assignments, same ordering, same WAL entries.
- **FR-012**: A run in which every batch fails MUST be reported as a failure of the call (`success: false` with an error message) instead of as a successful run with nothing reclassified.
- **FR-013**: Tests MUST cover, using a stub or recorded classifier: a run in which one batch is cut off on every attempt (other batches' results kept, failure reported); a batch cut off on the first attempt and recovered by retry; and the token limit staying at or below the ceiling. Tests MUST cover both the entity and relation handlers.

### Key Entities *(if applicable)*

- **Classification batch**: A fixed-size group of entities or relations sent to the classifier in one call. A batch either succeeds, yielding assignments, or fails as a unit.
- **Failed batch report**: The `failed_batches` and `failed_count` values in a reprocess response, giving the operator the extent of work left undone.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: A reprocess run over more than 3,000 entities, in which at least one batch is cut off on every attempt, completes and returns results for all other batches.
- **SC-002**: Across all batches that succeed, 100% of their assignments are present in the dry-run plan or applied in a real run, regardless of failures elsewhere in the run.
- **SC-003**: Every classification call's requested output-token limit is at or below the configured ceiling, in all tests, for every provider path.
- **SC-004**: A cut-off batch that succeeds on retry produces no failure in the response.
- **SC-005**: For a run with no failures, the response differs from the pre-change response only by `failed_count: 0` and `failed_batches: 0`.
- **SC-006**: An operator can tell from the response alone whether any entities or relations were left unclassified, and how many.
- **SC-007**: Cost attribution on token-usage records separates classification calls from extraction calls.

## Assumptions

- Whether to split the batch or retry with a larger token limit (FR-003) is a design choice for the Plan stage; either satisfies the requirement.
- Only one recovery step is required per batch, as the issue suggests (retry once, or split once). Deeper recursive splitting is allowed but not required.
- A failed batch's items are not retried later in the same run and not tracked individually by ID in the response; counts are sufficient. Re-running the scope picks them up again, since they were left unchanged.
- The call reports `success: true` with failure counts when at least one batch succeeded (or the scope is empty), and `success: false` only when every batch fails (FR-012). This keeps partial progress usable while still flagging total failure.
- Non-truncation batch errors (network, authentication, provider errors) are treated the same as truncation: the batch is marked failed and the run continues. A run where the provider is persistently unavailable ends up in the all-batches-failed case (FR-012).
- `REPROCESS_BATCH_SIZE` stays at 50; changing it is not part of this issue.
- The suggested `64 + 16 * batch_len` formula is one acceptable scaling; the exact constants are a Plan-stage decision as long as FR-001 and FR-002 hold.
- The new response fields are additive, so existing callers (the Liminis app) that ignore unknown keys stay compatible. The changelog fragment names the added fields.

## Out of Scope *(optional)*

- Switching classification to tool-use or structured output (a possible follow-up).
- Changing regular episode extraction's truncation handling.
- Changing the batch size, classification prompts, or the models used.
- Reporting per-entity IDs of failed items.
- Fixing the IPC layer's `success: true` logging for calls whose payload reports `success: false`.
- Automatic re-run or resume of failed batches within the same call.

## Source References *(optional)*

- GitHub issue #936 (observed on 0.21.0, workspace with about 3,000 off-ontology entities)
- `specs/177-reprocess-entity-types-re/spec.md` (entity reprocess behavior, FR-010 "leave unchanged")
- `specs/175-*` / relation reprocess spec (relation analog)
