# Knowledge Garden 0.1.0 development build

**Release status — incomplete.** This is the evidence checklist for [#36](https://github.com/nicolas-found42/knowledge-garden/issues/36) and [the parent specification](https://github.com/nicolas-found42/knowledge-garden/issues/1). Use a disposable collection. The [current acceptance matrix](pivot-acceptance.md) tracks integrated desktop checks, including migration and removal safety.

## Install, start and recover

Follow the [build prerequisites](../README.md#run-and-build) on Apple Silicon macOS 26 or newer. Run `npm ci` and `npm run package:app` in the checkout. The development build has no Developer ID signing or notarization. Bundled Whisper and the English meaning model work locally. Visual interpretation needs the separately installed Ollama executable and Qwen model described in the README. Jev requires OpenRouter credentials and a network connection. Its use may incur charges. See [provider policy](implementation/provider-policy.md).

For an installed test, use an isolated Mac account without an existing collection. Copy the built bundle from `src-tauri/target/release/bundle/macos/` to Applications and launch it from Finder. An eligible installation defaults to launch at login. **Launch at login** controls this setting. Closing the reader leaves watching active. Select **Open reader** in the menu bar to return, or **Quit Knowledge Garden** to stop the worker.

After an interruption, reopen with the same collection and allow recovery to finish. Reconnect missing volumes before acting on absent files. If recovery reports damaged or ambiguous data, quit and preserve the entire collection, including hidden directories. Keep a verified independent backup before testing any repair. Test restores on a separate copy. The default location is `~/Library/Application Support/com.nicolasfound.knowledgegarden/collection`. Do not erase originals or use the workload against an existing collection.

## Evidence and limits

On 2026-12-15 the development host was Mac17,9, Apple Silicon, 48 GiB, macOS 27.0.1 (26A434). With provisioned resources, `npm run tauri -- build --bundles app --no-sign --no-binary-patching -- --locked` produced a 2.01 GiB bundle. The app, MIME and container helpers and Whisper runner were arm64. SHA-256 matched the pinned meaning model and Whisper weights. Run `python3 scripts/verify-macos-bundle.py` after building the unsigned bundle. It reads the actual plist, checks the app and bundled native code for arm64 and unresolved library paths, and verifies the seven model and runtime hashes without launching the application. The debug CI job passes its bundle path explicitly. This was a packaging inspection. Installation, signing, startup and desktop operation on the 16 GiB target remain open.

- **#28 and #80.** The lifecycle test starts a hidden worker in a child process, suspends only that child, changes and disconnects its watch, resumes and reconnects it, then starts a new worker after controlled shutdown. It checks counts, identity and retained bytes. The controlled-exit model explored 24 distinct states. Menu-bar operation, installed registration, sleep and login still need physical verification.
- **#29 and #30.** Loopback HTTP and scripted providers exercise disconnects, quota and delayed recovery. A simulated denial repeated 100 times never reached the credential reader. The macOS provider requires confirmed noninteractive access before any Keychain lookup. Rebuild checks cover corrupt records, conflicting page identities, checkpoints and lost caches. Private SQLite databases hold sorted source and page inventories during rebuild. Whole-collection passes remain and a large interrupted rebuild is unqualified.
- **#31 and #32.** Run `npm run test:ui:integration -- -t "ordinary vault links"` for reciprocal Markdown links between the source and four named pages, including one mention without facts, and original-byte checks on six fixtures. It never starts Obsidian. The earlier interactive attempt triggered repeated Keychain dialogs and was stopped. Simulated DOM tests cover keyboard paging through the structured canvas, opening and closing a source neighborhood, retaining filter selection across a late response, an unfinished search during import, returning to a saved trail position, reopening a page with Back to the filtered results, and recovering the previous search after removal. Actual editor behavior, playback, native focus, VoiceOver and screen geometry remain unverified.
- **#33 and #35.** See [workload and budgets](implementation/bulk-import-budgets.md). The bc9f6d3 workload verified 480 supported facts across 40 reports and 1,200 across 100 reports. Search and open p95 including lock wait was 332 ms and 276 ms respectively. Earlier 100-report runs under load reached 1.76 s and 2.81 s. A small synthetic pilot cannot establish target throughput, growth, accessibility of distant items or responsiveness under concurrent desktop use.
- **#34.** Run `python3 scripts/semantic-replay.py > replay.json` after provisioning assets. The script checks its fixture digest before and after testing. It runs fixed regression cases and measures local English retrieval. The success condition is that every selected assertion passes and all eight positive queries produce records. The [offline results and returned candidates](implementation/semantic-replay.json) at bc9f6d3 show 20 of 20 cases passed, including two wrong-addition, two wrong-deletion, two identity, one qualification and one provenance case. The expected page ranked first on 8/8 positive queries and 4/4 absent queries returned nothing (three calibration cases and one held out). Of 25 titles returned, 17 were additional candidates. For example, a river trip also surfaced a storm report. Extra returned titles require review. Repeated examples, injected bad drafts and simulated outages provide no estimate of live model accuracy. Independent labels, approved live evaluation and workload-specific accuracy thresholds remain open.

## Dependency checks

The frontend lockfile passed `npm audit`. On 2026-12-15 the RustSec audit
reported 13 vulnerabilities in seven packages before updating the native
lockfile. After 13 compatible updates it reported zero vulnerabilities.
Four unmaintained dependencies remain (`chrono`, `paste`, `proc-macro-error`
and `unsafe-libyaml`). An unsoundness warning remains for the Rust `glib`
crate, which `cargo tree --target aarch64-apple-darwin -i glib` excludes on
this target. The GMime helper separately includes the native GLib library.
These results describe the lockfiles on this branch.

## Requirements and evidence

Story numbers and observable criterion numbers follow the parent issue in order. Each row points to repeatable checks, not an assertion of release acceptance. Native names refer to `src-tauri/tests/<name>.rs`. Reader and integration refer to `src/reader.test.ts` and `src/application.test.ts`. Where earlier requirements conflict with [ADR 0009](adr/0009-sources-are-the-content-authority.md), source evidence controls current knowledge. The old behavior stays visible in this table so the difference can be reviewed.

| Stories | Criteria | Outcome and evidence |
| --- | --- | --- |
| 1, 3, 7–8, 31 | 1, 7, 21, 28 | Picker, drop, retained bytes, file coverage and locators in integration, `universal_intake`, `container_import`, `pdf_import`, `photo_import`, `spreadsheet_import`, `audio_workflow`, `video_workflow`. Desktop media interactions remain open. |
| 2 | 1, 7 | Repository and conversation scope in `repository_ingestion`, `conversation_import`. |
| 4, 55–56 | 1, 16 | Watch, removal, disconnect and reconnect in `watched_directories`, `collection_workflow` and integration. Removal safety remains a release gate. |
| 5–6 | 1–2 | Explicit URLs and reference boundaries in `url_import`. |
| 9, 30, 32 | 3, 7, 21 | Supported claims, types, directions and qualifiers in `prose_knowledge`, `collection_workflow`, `video_provenance`. Live quality remains open. |
| 10–14 | 6, 8, 11 | Reading, disclosure, presentation changes, history and restoration in reader and integration. |
| 15–17, 19–21, 25 | 4–5 | Titles, tags, keywords, scope, result excerpts and page links in reader and `collection_workflow`. |
| 18, 58 | 4, 23 | Local offline retrieval across restart and rebuild in `meaning_search`. |
| 22–24 | 4–5, 8 | Connecting paths, evidence and Boolean constraints in `path_exploration`, `boolean_queries` and reader. |
| 26–29 | 6, 8 | Alternative groupings, memberships, paging and expansion in `collection_groups` and reader. |
| 33–36 | 8–9 | Side-by-side comparison, uncertain dates, ordering and gaps in `comparison`, `timeline_navigation`, `gap_inspection` and reader. |
| 37–40 | 8, 10 | `trails`, `saved_views` and `cold_rebuild` cover navigation and existing records. Current trails are temporary. Legacy view support does not fulfill new named-view authoring. |
| 41–42, 45 | 19–20 | Ordinary links, moves and ambiguous identities in integration, `collection_workflow` and `cold_rebuild`. Plugin-free Obsidian remains open. |
| 43–44 | 17–18 | `cold_rebuild` and `collection_workflow` cover external changes and recovery. Under ADR 0009 external edits cannot override source facts. Migration safety is unverified. |
| 46–54, 57 | 12–15, 17 | Ordering, duplicates, replacements, corrections, separate events, independent support, partial updates and races in `collection_workflow`, `long_text_integration`, `processing_status`. Packaged replay remains open. |
| 59, 68–69 | 23, 30 | Offline intake, provider backpressure and recovery in `provider_http` and `collection_workflow`. |
| 60–62 | 24, 26 | Close, Quit, restart and interruption in `background_lifecycle`, `watched_directories` and `formal/controlled-exit`. Physical checks remain open. |
| 63–64 | 25–26 | `bulk_import_workload` and `collection_groups`. Full target and repeated measurements remain open. |
| 65 | 22 | `cold_rebuild`, `meaning_search`, `collection_groups`, `saved_views`. Source authority applies to recovered evidence. |
| 66–67 | 29, 31 | `provider_http`, `prose_knowledge` and the frozen replay. Current routing uses remote Jev and local Qwen and Whisper. ADR 0009 supersedes other cloud model choices. |
| 70 | 27 | Reader focus, keyboard and return-path assertions. Real assistive technology remains open. |
