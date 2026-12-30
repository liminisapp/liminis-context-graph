# Feature Specification: Decode a string-encoded entities/edges array instead of failing `schema_invalid`

**Feature Branch**: `fabrik/issue-1056`
**Created**: 2026-12-08
**Status**: Specified
**Input**: User description: "Implements community request #1017. #1017 is the reporter-facing record; this is the spec.

## Problem

Claude models occasionally emit a nested array `tool_use` parameter as a JSON-encoded string: `{\"entities\": \"[{\\\"name\\\": …}, …]\"}` instead of `{\"entities\": [ … ]}`. lcg deserialises the input straight into `struct EntityPayload { entities: Vec<Value> }` (`crates/core/src/extractor.rs`, around line 1387; the edge equivalent around 1426; the `from_str` variants around 2903 and 2932). serde reports a string where a sequence was expected, `classify_parse_failure` returns `schema_invalid`, and the unit commits nothing although the data is complete. #1017 saw it with `claude-haiku-5-5` on 0.24.0; in a batch it surfaces as an `error` item.

## Change

1. Before deserialising, in all four places: if `entities` (or `edges`) is a `Value::String`, try `serde_json::from_str::<Value>` on it once. If that yields an array, use it and continue as normal, so `salvage_items` (ADR-0342) applies to the decoded items. Otherwise keep today's `schema_invalid` path unchanged.
2. Record the repair in telemetry (for example `structured_output_parse` with `outcome: \"decoded_string_array\"`, or the existing `defensive_parse` flag where there is one), so it is visible how often it happens.
3. Share one helper rather than four copies.
4. Changelog fragment (Fixed).

## Constraints

- Decode at most once; never recurse. A string that isn't a JSON array still fails as today.
- No change to prompts, tool schemas, retry policy or storage.

## Acceptance criteria

1. Unit tests for entities and edges, in both the Anthropic `tool_use` path and the `from_str` path: a string-encoded array parses to the same result as the plain array; a string holding an object, invalid JSON or a non-array value still gives `schema_invalid`.
2. A string-encoded array with one malformed item salvages the others (ADR-0342).
3. The telemetry marker is emitted on repair.
4. Full suite passes.

## References

#1017, ADR-0342, #1015 (extractor retry); `crates/core/src/extractor.rs` (`parse_entity_response`, the edge parser, the `from_str` variants, `classify_parse_failure`, `salvage_items`)."

## Background

Claude models occasionally emit a nested array parameter of a `tool_use` call as a JSON-encoded *string* rather than a real array. For extraction, that means `{"entities": "[{\"name\": …}, …]"}` arrives instead of `{"entities": [ … ]}`. The extractor deserialises the payload directly into a typed struct expecting a sequence, so the string is rejected, the failure is classified `schema_invalid`, and the whole extraction unit commits nothing — even though the model returned complete, usable data. The same applies to the `edges` array.

Community request #1017 observed this with `claude-haiku-5-5` on release 0.24.0; in a batch run it surfaces as an `error` item. #1017 is the reporter-facing record; this issue is the spec for the fix.

Four parse sites are affected: the entity and edge parsers on the Anthropic `tool_use` path, and the entity and edge parsers on the plain-text (`from_str`) path. Malformed individual items are already tolerated by the salvage behaviour recorded in ADR-0342; a string-encoded array should flow into that same behaviour once decoded.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Recover entities/edges from a string-encoded array (Priority: P1)

An operator running extraction against a Claude model that sometimes string-encodes the `entities` or `edges` array wants those units to commit their data instead of failing.

**Why this priority**: This is the defect itself — complete data is being discarded and the unit reported as an error.

**Independent Test**: Feed each of the four parse sites a payload whose `entities`/`edges` value is a JSON string containing a valid array, and compare the result with the same payload using a plain array.

**Acceptance Scenarios**:

1. **Given** a `tool_use` input `{"entities": "<JSON array text>"}`, **When** the entity response is parsed, **Then** the result equals that of `{"entities": <the same array>}`.
2. **Given** a `tool_use` input `{"edges": "<JSON array text>"}`, **When** the edge response is parsed, **Then** the result equals that of the plain-array form.
3. **Given** plain-text (`from_str`) content whose `entities` or `edges` value is a string-encoded array, **When** parsed, **Then** the result equals that of the plain-array form.

---

### User Story 2 - Non-array strings still fail as today (Priority: P1)

A string that does not decode to an array must not be silently accepted or guessed at.

**Why this priority**: The repair must be narrow; widening it would mask genuine model failures and change retry behaviour.

**Independent Test**: For each of the four parse sites, supply a string holding a JSON object, invalid JSON, and a non-array JSON value (e.g. number, string, `null`), and confirm each yields `schema_invalid` exactly as before.

**Acceptance Scenarios**:

1. **Given** `entities`/`edges` is a string holding a JSON object, **When** parsed, **Then** the outcome is `schema_invalid`.
2. **Given** it is a string that is not valid JSON, **When** parsed, **Then** the outcome is `schema_invalid`.
3. **Given** it is a string holding a non-array JSON value, **When** parsed, **Then** the outcome is `schema_invalid`.
4. **Given** it is a string that decodes to another JSON string (double-encoded), **When** parsed, **Then** it is not decoded a second time and the outcome is `schema_invalid`.

---

### User Story 3 - Salvage still applies to decoded items (Priority: P2)

When a string-encoded array contains one malformed item, the well-formed items are kept, as with a plain array.

**Why this priority**: Keeps the repair consistent with ADR-0342 rather than creating a second, stricter path.

**Independent Test**: Parse a string-encoded array containing several valid items and one malformed item; confirm the valid items are returned and the malformed one is handled as ADR-0342 prescribes.

**Acceptance Scenarios**:

1. **Given** a string-encoded `entities` array with one malformed item, **When** parsed, **Then** the other items are salvaged exactly as they would be from a plain array.

---

### User Story 4 - Repair is visible in telemetry (Priority: P2)

An operator wants to know how often the repair happens, so the model-behaviour trend can be tracked.

**Why this priority**: Without a marker the fix would hide the frequency of the underlying model quirk.

**Independent Test**: Trigger a repair and inspect the emitted structured-output-parse telemetry; trigger a clean parse and confirm no repair marker.

**Acceptance Scenarios**:

1. **Given** a payload that needed the string-array decode, **When** parsing completes, **Then** the telemetry for that parse carries a marker identifying the repair, distinguishable from a clean parse and from other recovery outcomes.
2. **Given** a plain-array payload, **When** parsing completes, **Then** no such marker is emitted.

---

### Edge Cases

- String holds an empty array (`"[]"`): decodes to an empty array and behaves as an empty plain array does today.
- String holds a JSON array with surrounding whitespace: decodes normally.
- String holds an array wrapped in a markdown fence or prose: not decoded by this repair; stays `schema_invalid` (the existing fence/prefix handling of the `from_str` path applies to the outer content only).
- String holds a double-encoded array (a string containing a string containing an array): not decoded; `schema_invalid`.
- `entities`/`edges` key absent or `null`: behaviour unchanged.
- A payload that is already a real array: untouched and no repair marker.
- A `from_str` payload that is already recovered by existing defensive parsing and *also* has a string-encoded array: both indications are recorded, or the one chosen must still be distinguishable as including the array decode (see FR-005).

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: In all four parse sites (entities and edges, on both the Anthropic `tool_use` path and the `from_str` path), if the `entities` / `edges` value is a JSON string, the system MUST attempt to parse that string as JSON exactly once.
- **FR-002**: If that single decode yields a JSON array, the system MUST use it in place of the string and continue normal processing, so that item-level salvage (ADR-0342) applies to the decoded items.
- **FR-003**: If the string does not decode, or decodes to anything other than an array (object, string, number, boolean, `null`), the system MUST fall through to the existing `schema_invalid` path with unchanged behaviour.
- **FR-004**: The decode MUST NOT recurse or repeat; a double-encoded value is not unwrapped a second time.
- **FR-005**: When the decode repair is applied, the system MUST record it in structured-output-parse telemetry in a way that distinguishes it from a clean parse (for example a dedicated `decoded_string_array` outcome, or the existing defensive-parse indicator where one exists). Where a parse is both fence/prefix-recovered and array-decoded, the telemetry MUST NOT lose either indication.
- **FR-006**: The decode logic MUST live in a single shared helper used by all four sites rather than four copies.
- **FR-007**: The change MUST NOT alter prompts, tool schemas, the retry policy (#1015), or storage.
- **FR-008**: A changelog fragment of type *Fixed* MUST be added as `changelog.d/1056-<slug>.md`, per the repository's fragment convention.

### Key Entities *(if applicable)*

- **Extraction payload**: the model output carrying an `entities` or `edges` array, delivered either as a `tool_use` input or as plain text parsed with `from_str`.
- **Structured-output-parse telemetry event**: the existing event recording the outcome of parsing a model response (clean, recovered, malformed, …).

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: For all four parse sites, a payload with a string-encoded valid array produces a result identical to the equivalent plain-array payload.
- **SC-002**: For all four parse sites, 100% of string values holding an object, invalid JSON, or a non-array value (including double-encoded arrays) still yield `schema_invalid`.
- **SC-003**: A string-encoded array containing one malformed item returns the remaining well-formed items, matching plain-array salvage behaviour.
- **SC-004**: Every repaired parse emits the telemetry marker; no clean parse emits it.
- **SC-005**: The full existing test suite passes with no behavioural changes outside the repaired case.

## Assumptions

- The repair is applied only to the `entities` and `edges` values; other fields of the payload are out of consideration.
- Telemetry wording (a new outcome value versus reusing the defensive-parse flag) is left to planning, provided FR-005 holds and existing telemetry consumers are not broken.
- The salvage behaviour of ADR-0342 is unchanged and simply receives the decoded array.
- A repaired parse counts as a success for retry purposes (it never triggers the #1015 retry because nothing failed).

## Out of Scope *(optional)*

- Changes to prompts or tool input schemas to discourage string-encoding.
- Changes to retry policy or the extractor retry from #1015.
- Decoding other string-encoded fields, nested items, or double-encoded values.
- Repairing arrays embedded in prose or markdown fences within the string.
- Any change to storage or the on-disk/graph representation.

## Source References *(optional)*

- Community request #1017 (reporter-facing record; observed on `claude-haiku-5-5`, release 0.24.0)
- #1015 (extractor retry)
- ADR-0342 — salvage malformed extraction items (`docs/adr/0342-salvage-malformed-extraction-items.md`)
- `crates/core/src/extractor.rs`: `parse_entity_response`, the edge parser, the `from_str` variants, `classify_parse_failure`, `salvage_items`
