"""Partition Cargo test targets by measured runtime on hosted Apple Silicon."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import time

ROOT = Path(__file__).resolve().parents[1] / "src-tauri"
STARTUP = "clean_restart_of_nine_small_sources_opens_the_reader_promptly"

# All other integration targets, including newly added ones, run in 'core'.
# Real Whisper inferences are serial within a runner to bound memory usage.
SUITES = {
    "package": {"background_lifecycle"},
    "collections": {
        "collection_workflow", "path_exploration", "collection_groups",
        "pdf_import", "photo_import", "watched_directories", "meaning_search",
        "visual_inference", "visual_queue", "saved_views",
    },
    "core": set(),
}
AUDIO = {
    "package": {"real_local_acoustic_challenges_overlap", "real_local_acoustic_challenges_low_noise"},
    "collections": {
        "pinned_local_whisper_accepts_aac_m4a_through_application_import",
        "real_local_acoustic_challenges_accent",
    },
    "core": {
        "pinned_local_whisper_import_retrieval_evidence_restart_and_seek_fallback",
        "real_local_acoustic_challenges_partial_sentence",
    },
}


def partition(names, groups):
    remaining = set(names)
    result = {}
    for lane, assigned in groups.items():
        if missing := assigned - remaining:
            raise ValueError(f"Missing or duplicate tests in {lane}: {sorted(missing)}")
        result[lane] = set(assigned)
        remaining -= assigned
    result["core"].update(remaining)
    return result


def capture(*args):
    return subprocess.check_output(args, cwd=ROOT, text=True)


def build(lane):
    metadata = json.loads(capture("cargo", "metadata", "--format-version=1", "--locked", "--no-deps"))
    package, = metadata["packages"]
    targets = [t for t in package["targets"] if "custom-build" not in t["kind"]]
    integrations = {t["name"] for t in targets if "test" in t["kind"]}
    selected = partition(integrations - {"audio_workflow"}, SUITES)[lane] | {"audio_workflow"}
    args = ["cargo", "test", "--locked", "--no-run", "--message-format=json-render-diagnostics"]
    for name in sorted(selected):
        args.extend(["--test", name])
    if lane == "core":
        args.extend(["--lib", "--bins", "--examples"])
        for target in targets:
            if "bench" in target["kind"]:
                args.extend(["--bench", target["name"]])
    artifacts = {}
    for line in capture(*args).splitlines():
        event = json.loads(line)
        if event["reason"] == "compiler-artifact" and event["profile"]["test"] and event["executable"]:
            target = event["target"]
            artifacts[target["src_path"]] = event["executable"]
    # Never silently lose a harness, even if Cargo's output changes.
    expected = {t["src_path"]: t["name"] for t in targets
                if ("test" in t["kind"] and t["name"] in selected)
                or ("test" not in t["kind"] and lane == "core")}
    if artifacts.keys() != expected.keys():
        raise ValueError(f"Unexpected Cargo test targets: {artifacts.keys() ^ expected.keys()}")
    return {path: (expected[path], exe) for path, exe in artifacts.items()}


def cases(exe, *args):
    return {line.removesuffix(": test") for line in capture(exe, "--list", *args).splitlines()
            if line.endswith(": test")}


def run(exe, *args, use_scratch=True):
    print(f"Running {Path(exe).name} {' '.join(args)}", flush=True)
    start = time.monotonic()
    env = os.environ.copy()
    if use_scratch and "KG_TEST_TMPDIR" in env:
        env["TMPDIR"] = env["KG_TEST_TMPDIR"]
    subprocess.run([exe, *args], cwd=ROOT, env=env, check=True)
    print(f"{Path(exe).name} completed in {time.monotonic() - start:.1f}s", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("lane", choices=SUITES)
    lane = parser.parse_args().lane
    artifacts = build(lane)
    if lane == "package":
        startup = next(exe for name, exe in artifacts.values() if name == "background_lifecycle")
        if STARTUP not in cases(startup, "--ignored"):
            raise ValueError("Missing isolated reader startup test")
        run(startup, "--ignored", "--exact", "--nocapture", STARTUP, use_scratch=False)
    for name, exe in sorted(artifacts.values()):
        if name == "audio_workflow":
            selected = partition(cases(exe), AUDIO)[lane]
            run(exe, "--test-threads=1", "--exact", *sorted(selected))
        else:
            # hdiutil cannot attach the watched-directory fixture underneath
            # another mounted disk image. Use the runner's actual filesystem.
            run(exe, use_scratch=name != "watched_directories")


if __name__ == "__main__":
    main()
