"""Run a fixed, offline set of provider integrity and local retrieval checks."""
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
NATIVE = ROOT / "src-tauri"
CASES = {
    "collection_workflow": {
        "complete_newer_revision_updates_current_knowledge_in_place": "replacement",
        "explicit_v17_count_only_correction_updates_just_the_count": "correction",
        "separate_v18_observation_keeps_corrected_v17_current_and_linked": "identity",
        "reimporting_old_and_duplicate_revisions_keeps_latest_current_value": "ordering",
        "independently_acquired_duration_support_survives_replacement": "support",
        "incomplete_replacement_remains_pending_through_restart_then_recovers_coherently": "partial extraction",
        "same_label_people_from_separate_sources_remain_distinct": "identity",
        "broad_replacement_approval_cannot_delete_duration_still_present_in_evidence": "wrong deletion",
        "repeated_bad_omission_drafts_stop_without_changing_current_original_or_facts": "wrong deletion",
        "prolonged_offline_import_survives_restart_and_cache_loss_then_resumes_automatically": "outage",
    },
    "photo_import": {
        "photo_caption_cannot_be_published_as_an_authenticated_capture_date": "provenance",
        "injected_wrong_ocr_remains_a_qualified_transcription_and_cannot_become_a_count": "qualification",
    },
    "video_provenance": {
        "fruit_and_visits_do_not_establish_a_relationship": "wrong addition",
        "quoted_question_or_negation_is_not_an_asserted_relation": "wrong addition",
        "explicit_relation_in_one_transcript_is_accepted": "support",
    },
    "provider_http": {
        "actual_http_quota_response_remains_distinct_and_recoverable": "quota",
        "openrouter_rejects_other_models_and_fallbacks_before_connecting": "routing",
        "disconnect_after_headers_is_an_outage_but_complete_invalid_json_is_not": "outage",
        "real_http_service_outages_do_not_become_exhausted_semantic_failures": "unavailability",
    },
    "meaning_search": {
        "offline_meaning_search_returns_labeled_pages_after_restart_and_rebuild": "retrieval",
    },
}


def digest():
    # Include embedded expected values, external fixtures and the selection above.
    sha = hashlib.sha256(json.dumps(CASES, sort_keys=True).encode())
    tests = NATIVE / "tests"
    inputs = [tests / f"{target}.rs" for target in CASES]
    inputs.extend(path for path in (tests / "fixtures").rglob("*") if path.is_file())
    for path in sorted(inputs):
        sha.update(path.relative_to(tests).as_posix().encode() + b"\0")
        sha.update(hashlib.sha256(path.read_bytes()).digest())
    return sha.hexdigest()


def main():
    frozen = (ROOT / "scripts/semantic-replay.sha256").read_text().strip()
    if digest() != frozen:
        raise SystemExit("Replay cases or fixtures changed. Review the expected values before freezing a new digest.")
    failures = []
    totals = {}
    candidates = []
    for target, cases in CASES.items():
        result = subprocess.run(
            ["cargo", "test", "--locked", "--manifest-path", str(NATIVE / "Cargo.toml"),
             "--test", target, "--", "--exact", "--show-output", "--test-threads=1", *cases],
            cwd=ROOT, env={**os.environ, "OPENROUTER_API_KEY": "offline-test-only"},
            text=True, stdout=subprocess.PIPE,
        )
        print(result.stdout, file=sys.stderr)
        summary = re.search(r"test result: ok\. (\d+) passed; 0 failed; 0 ignored;", result.stdout)
        if result.returncode or not summary or int(summary[1]) != len(cases):
            failures.append(target)
        for case, category in cases.items():
            counts = totals.setdefault(category, {"cases": 0, "passed": 0})
            counts["cases"] += 1
            if f"test {case} ... ok" in result.stdout:
                counts["passed"] += 1
        for line in result.stdout.splitlines():
            if "KG_RETRIEVAL " in line:
                candidates.append(json.loads(line.split("KG_RETRIEVAL ", 1)[1]))
    if len(candidates) != 8 or digest() != frozen:
        failures.append("missing retrieval observations or fixture drift")
    print(json.dumps({
        "mode": "deterministic integrity checks and local English retrieval",
        "live_provider": False,
        "fixture_sha256": frozen,
        "revision": subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip(),
        "categories": totals,
        "failed_or_incomplete_suites": failures,
        "retrieval": {
            "queries": len(candidates),
            "top_one_misses": sum(row["titles"][:1] != [row["expected"]] for row in candidates),
            "returned": sum(len(row["titles"]) for row in candidates),
            "other_titles": sum(title != row["expected"] for row in candidates for title in row["titles"]),
            "cases": candidates,
        },
    }, indent=2))
    return int(bool(failures))


if __name__ == "__main__":
    sys.exit(main())
