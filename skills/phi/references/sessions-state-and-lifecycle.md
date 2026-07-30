# Sessions, state, and lifecycle

Durable sessions live under `$PHI_HOME/sessions`. Metadata identifies sessions; `state.json` contains normalized messages, capability lifecycle records, and current selection; `events.jsonl` records user, compute, and capability events. Treat all as potentially sensitive: inspect only safe metadata and do not copy conversation content or arguments into reports.

A new session is a new durable conversation. Resume loads saved conversation and completed actions but uses current configuration, not a historical configuration snapshot. Preferences influence new-session selection; a session records its selection as it proceeds.

Configuration and skill edits do not rewrite messages. Later and resumed turns can observe current configuration and skills; use `/reload` to validate and adopt configuration before the next open-conversation turn. A fresh chat is the cleanest verification of discovery and initial instructions. The session starting directory controls relative compute, script, plugin, and process paths, so checkout, configuration, and workspace may differ. Check `phi --json status` and `phi.session()` before relative work.

Before resuming, identify the intended session by safe metadata and confirm workspace. After a failed reload or interrupted turn, correct configuration separately, run `phi check-config`, then retry explicitly. Cancellation stops active work but does not prove external mutations were undone. Keep opt-in logs private and do not combine stdout logging with JSON or RPC output.
