# Improve terminal reliability, local context management and optional diagnostics

Long tool output and a full steering queue can freeze the TUI or grow process
memory. This change uses nonblocking steering, bounded command/file previews,
and stream idle/finalization deadlines for OpenAI and Anthropic responses.

Assistant Markdown wraps by terminal display width, preserves graphemes and
reflows on resize. `/preview` provides a local fallback; a uniquely registered
user preview plugin takes precedence. Plugin collisions keep their existing
diagnostics and protected built-in commands remain reserved.

Context compaction builds a deterministic local brief without a model call.
The `session_recall` tool searches and pages the complete session history.
Nightly Dream remains separate: it consolidates daily memory notes with a model
and now requires explicit `[experimental] nightly_dream = true` in the selected
user profile. Startup, installation and scheduled workers enforce that opt-in;
manual `/dream` and schedule management remain available when disabled.

Optional local diagnostics record numeric/category metrics for provider,
tool and UI work, bounded log rotation, independent UI heartbeats and offline
summaries grouped by source fingerprint. Diagnostics are disabled by default
and exclude prompts, replies, credentials, paths, URLs and tool arguments.

Validation commands and final results are recorded in the associated change
package. The review covers all local changes relative to upstream `2160237`;
generated binaries and runtime caches are excluded.

Validation: 1862 default tests passed, 1 ignored; 37 real WASM component tests
passed; all-target WASM check, x86-64 GNU release build and both terminal
regression scripts passed. The release binary also passed local diagnostics
and Nightly Dream opt-in smoke checks. Existing repository-wide formatting
differences remain; this PR avoids reformatting the full TUI/config files.
