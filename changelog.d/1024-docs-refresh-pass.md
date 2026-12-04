### Documentation

- **Complete refresh of the published documentation site (#1024).** Every page in the site's
  sidebar, and the landing page, was re-read and checked against the code; wrong statements were
  fixed and removed features deleted. Corrections a reader would notice:
  - Getting Started: released macOS and Linux binaries link OpenSSL 3 dynamically and need it
    installed (only Windows links it statically); Windows install (PowerShell installer, `.zip`,
    named-pipe endpoint) is documented, and `lcg-eval` is noted as shipping.
  - Configuration is the single list of environment variables and CLI flags. It adds
    `LCG_LBUG_HOME` and `--connect-eager` and states missing defaults; telemetry no longer gives a
    30 s `LCG_SHUTDOWN_TIMEOUT_MS` default (it is 5000 ms).
  - IPC & MCP Reference: ten streaming methods, not six; `knowledge_process_batch` heartbeats and
    is not bridged to MCP; `summary_embedding` (#470) is live; unknown params produce a `warnings`
    entry rather than being silently ignored; the non-existent `knowledge_graph_search` is gone.
  - The evaluation pages lead with what each `lcg-eval` evaluation measures, how to run it, and the
    latest recorded result with its source run, instead of "pending" sections. The full-corpus
    runbook describes the current scripts. Superseded material (the April 2026 Python-pipeline
    rankings, the July 2026 run narrative, the #823 acceptance plan) moved to `docs/history/`.
  - Links to the old `verveguy/liminis-context-graph` repository now point at
    `liminisapp/liminis-context-graph`, and links to unpublished files that 404'd on the site now
    use GitHub URLs. `docs/llms.txt` lists every sidebar page.
  No page URL changed. No raw-socket client behaviour changed.
