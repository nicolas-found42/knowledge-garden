## Agent skills

### Issue tracker

Track issues and specs in GitHub Issues for `nicolas-found42/knowledge-garden`. Before issue operations, read `docs/agents/issue-tracker.md`.

### Triage labels

Use the five default triage labels. Before triaging or applying triage labels, read `docs/agents/triage-labels.md`.

### Domain docs

Use `GLOSSARY-MAP.md` to locate domain glossaries, starting with the project-wide `GLOSSARY.md`; record project-wide decisions in `docs/adr/`. Before exploring a domain or recording a decision, read `docs/agents/domain.md`.

### Headless collection verification

Use `npm run test:ui:integration -- -t "ordinary vault links"` on the Mac for
automated Markdown interoperability checks. It generates a disposable collection
and validates local links without starting an editor. Launching an isolated
Obsidian profile during QA caused repeated macOS Keychain dialogs. Keep automated
checks headless and leave interactive editor verification separate. Never reset
a keychain as part of QA.
