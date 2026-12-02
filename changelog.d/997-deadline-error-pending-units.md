### Fixed

- **`knowledge_process_document` deadline error no longer claims committed units (#996).** The `knowledge_process_document` deadline error no longer says units were committed: they are left pending and a retry extracts them again (#996).
