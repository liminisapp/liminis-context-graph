### Fixed

- **A document revision now supersedes doc-less chunk-mode episodes of the same source (#1055,
  implements #1053).** `knowledge_process_document` found the chunk-mode episodes to replace by
  `doc_id` alone, so a client that called `knowledge_process_chunk` with a `source_file` and no
  `doc_id` ended up with the old episodes live beside the document's, and the same text counted
  twice. Each revision now also supersedes live, chunk-mode episodes of the same group that have no
  `doc_id` and whose stored `source_file` equals the document's `doc_id` (or, for legacy rows with
  no stored `source_file`, that `knowledge_delete_by_source` attributes to it), and lists them in
  `mode_transition_superseded_episode_uuids`. This includes strays written in chunk mode after an
  earlier revision. Exact identity only: no prefix or substring match, and episodes with a different
  `doc_id`, document-mode episodes and other groups are never touched. Not **BREAKING**: the
  response field and its type are unchanged, and no storage, WAL or contract change is involved.
  Clients that worked around this by calling `knowledge_delete_by_source` can stop; that call also
  removes document-mode rows.

### Documentation

- **Chunk-to-document guidance (#1055).** `docs/integrator-guide.md` tells chunk-mode clients that
  may later switch to send `doc_id` (or a `source_file` equal to the future `doc_id`) and states what
  the fallback matches and excludes; [ADR-1055](docs/adr/1055-document-mode-adopts-docless-chunk-rows.md)
  records the decision and amends ADR-0785 FR-023.
