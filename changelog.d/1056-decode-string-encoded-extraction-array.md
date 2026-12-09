### Fixed

- **Extraction no longer fails when a model string-encodes the `entities`/`edges` array (#1056, #1017).**
  Claude models occasionally return that array as a JSON-encoded string
  (`{"entities": "[{...}]"}`) instead of a real array; the unit was classified `schema_invalid`
  and committed nothing even though the data was complete. The array is now decoded once (never
  recursively, and only when the string holds a JSON array) and goes through the normal per-item
  salvage. Any other string still fails as `schema_invalid`. Each repair emits a new
  `structured_output_repair` telemetry event (`repair: "decoded_string_array"`) alongside the usual
  `structured_output_parse`, and `lcg-eval` reports it as `structured_output.decoded_string_array`.
  No change to prompts, tool schemas, retry policy or storage.
