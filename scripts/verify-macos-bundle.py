"""Inspect a local macOS bundle without launching its reader or any helpers."""
import hashlib
import json
import os
from pathlib import Path
import plistlib
import re
import subprocess
import sys

NATIVE = Path(__file__).resolve().parents[1] / "src-tauri"
CONFIG = json.loads((NATIVE / "tauri.conf.json").read_text())


def require(condition, message):
    if not condition:
        raise SystemExit(message)


def command(*args):
    return subprocess.check_output(args, text=True).strip()


def sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def verify_native(path, contents):
    require(path.is_file() and path.resolve().is_relative_to(contents),
            f"Missing or external native file {path}")
    require("arm64" in command("lipo", "-archs", path).split(), f"Missing arm64 in {path}")
    if path.suffix != ".dylib":
        require(os.access(path, os.X_OK), f"Missing execute permission on {path}")
    metadata = command("otool", "-arch", "arm64", "-l", path)
    # Check load commands, excluding LC_ID_DYLIB (the library's own install name).
    def expand(name):
        return Path(name.replace("@loader_path", str(path.parent))
                    .replace("@executable_path", str(contents / "MacOS")))

    rpaths = [expand(value) for value in re.findall(
        r"cmd LC_RPATH\s+cmdsize \d+\s+path (.+?) \(offset", metadata)]
    for name in re.findall(
        r"cmd LC_(?:LOAD|REEXPORT)_DYLIB\s+cmdsize \d+\s+name (.+?) \(offset", metadata):
        if name.startswith(("/usr/lib/", "/System/Library/")):
            continue
        if name.startswith("@rpath/"):
            candidates = [root / name[7:] for root in rpaths]
        else:
            candidates = [expand(name)]
        require(any(file.is_file() and file.resolve().is_relative_to(contents)
                    for file in candidates), f"Unresolved dependency {name} in {path}")


def main():
    bundle = Path(sys.argv[1]) if len(sys.argv) == 2 else (
        NATIVE / "target/release/bundle/macos" / (CONFIG["productName"] + ".app"))
    require(len(sys.argv) <= 2, "Usage: python3 scripts/verify-macos-bundle.py [path-to-app]")
    contents = (bundle / "Contents").resolve(strict=True)
    resources = contents / "Resources"
    with (contents / "Info.plist").open("rb") as stream:
        info = plistlib.load(stream)
    for key, expected in {
        "CFBundleIdentifier": CONFIG["identifier"],
        "CFBundleShortVersionString": CONFIG["version"],
        "LSMinimumSystemVersion": CONFIG["bundle"]["macOS"]["minimumSystemVersion"],
    }.items():
        require(info.get(key) == expected, f"{key} must be {expected}, got {info.get(key)}")

    manifest = json.loads((resources / "meaning/manifest.json").read_text())
    runtime = "meaning/libonnxruntime." + manifest["runtime_version"] + ".dylib"
    files = [contents / "MacOS" / info["CFBundleExecutable"],
             resources / "audio/whisper-cli", resources / runtime]
    files.extend(contents / "MacOS" / Path(name).name for name in CONFIG["bundle"]["externalBin"])
    libraries = json.loads((NATIVE / "container-helper/gmime-runtime-lock.json").read_text())
    files.extend(resources / "container-runtime" / name for name in libraries["dylibs"])
    for path in files:
        verify_native(path, contents)

    # Check the same pins used to provision the local assets. The digest
    # sources live in the checkout, outside the bundle being inspected.
    meaning = (NATIVE.parent / "scripts/provision-meaning-assets.sh").read_text()
    audio = (NATIVE / "scripts/provision-audio-assets.sh").read_text()
    pins = {f"meaning/{Path(name).name}": digest for name, digest in
            re.findall(r"^fetch_model_file (\S+) ([a-f0-9]{64}) ", meaning, re.M)}
    require(len(pins) == 5, "Unexpected meaning-model asset list")
    pins["audio/ggml-large-v3-turbo.bin"] = re.search(
        r"^MODEL_SHA256=([a-f0-9]{64})$", audio, re.M)[1]
    pins[runtime] = re.search(r'const RUNTIME_SHA256: &str = "([a-f0-9]{64})"',
                              (NATIVE / "src/meaning.rs").read_text())[1]
    for name, digest in pins.items():
        path = resources / name
        require(path.resolve().is_relative_to(contents) and sha256(path) == digest,
                f"Unexpected packaged asset {name}")
    print(json.dumps({
        "bundle_id": info["CFBundleIdentifier"], "version": info["CFBundleShortVersionString"],
        "minimum_macos": info["LSMinimumSystemVersion"], "arm64_files": len(files),
        "verified_pins": pins, "launched": False,
    }, indent=2))


if __name__ == "__main__":
    main()
