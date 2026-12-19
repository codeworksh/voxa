"""Verify a packaged macOS Voxa.app bundle for its target architecture.

The bundle is copied to a temporary directory first so every runtime check
exercises a clean install outside the checkout. The bundled worker is verified
by version and by a real protocol handshake from the copied bundle.
"""
import argparse
import json
import pathlib
import platform
import plistlib
import re
import shutil
import struct
import subprocess
import sys
import tempfile

root = pathlib.Path(__file__).resolve().parents[1]
ARCH_TRIPLES = {
    "aarch64-apple-darwin": "arm64",
    "x86_64-apple-darwin": "x86_64",
}


def package_version(manifest):
    text = (root / manifest).read_text()
    match = re.search(r'^version = "([^"]+)"', text, re.M)
    assert match, f"missing version in {manifest}"
    return match.group(1)


def infer_arch(bundle):
    for part in bundle.parts:
        if part in ARCH_TRIPLES:
            return ARCH_TRIPLES[part]
    machine = platform.machine()
    if machine in ("arm64", "x86_64"):
        return machine
    raise AssertionError(f"cannot infer architecture for {bundle}; pass --arch")


def command_for_arch(argv, arch, host_arch):
    if arch == host_arch:
        return argv
    if host_arch == "arm64" and arch == "x86_64":
        return ["/usr/bin/arch", "-x86_64", *argv]
    raise RuntimeError(
        f"cannot run {arch} binaries on a {host_arch} host; slice inspection passed"
    )


def macho_archs(binary):
    result = subprocess.run(
        ["xcrun", "lipo", "-archs", str(binary)],
        capture_output=True,
        text=True,
        timeout=10,
    )
    assert result.returncode == 0, result.stderr
    return result.stdout.split()


def dynamic_dependencies(binary):
    result = subprocess.run(
        ["xcrun", "otool", "-L", str(binary)],
        capture_output=True,
        text=True,
        timeout=10,
    )
    assert result.returncode == 0, result.stderr
    deps = []
    for line in result.stdout.splitlines()[1:]:
        line = line.strip()
        if not line:
            continue
        deps.append(line.split(" (", 1)[0])
    return deps


def assert_system_dependencies(binary):
    for dep in dynamic_dependencies(binary):
        if dep.startswith(("/System/Library/", "/usr/lib/", "@rpath/")):
            continue
        raise AssertionError(f"{binary} has unbundled native dependency: {dep}")


def read_exact(stream, size):
    data = b""
    while len(data) < size:
        chunk = stream.read(size - len(data))
        if not chunk:
            raise AssertionError("worker closed its reply pipe early")
        data += chunk
    return data


def write_frame(stream, payload):
    stream.write(b"\x01" + struct.pack("<I", len(payload)) + payload)
    stream.flush()


def check_worker_handshake(worker, arch, host_arch, version):
    argv = command_for_arch([str(worker)], arch, host_arch)
    process = subprocess.Popen(
        argv,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    try:
        hello = json.dumps(
            {
                "type": "client_hello",
                "protocol_version": 1,
                "max_supported": 1,
                "client_version": version,
            },
            separators=(",", ":"),
        ).encode()
        write_frame(process.stdin, hello)
        header = read_exact(process.stdout, 5)
        assert header[0] == 1, header
        length = struct.unpack("<I", header[1:])[0]
        assert 0 < length <= 131072, length
        reply = json.loads(read_exact(process.stdout, length))
        assert reply["type"] == "worker_hello", reply
        assert reply["protocol_version"] == 1, reply
        assert reply["min_supported"] == 1 and reply["max_supported"] == 1, reply
        assert reply["worker_version"] == version, reply
        process.stdin.close()
        stderr = process.stderr.read()
        returncode = process.wait(timeout=10)
        assert returncode == 0, (returncode, stderr)
    finally:
        if process.poll() is None:
            process.kill()
            process.wait(timeout=10)


def check_code_signature(target, expected_id, entitlements_path):
    verify = subprocess.run(
        ["/usr/bin/codesign", "--verify", "--deep", "--strict", "--verbose=2", str(target)],
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert verify.returncode == 0, verify.stderr

    details = subprocess.run(
        ["/usr/bin/codesign", "-dvv", str(target)],
        capture_output=True,
        text=True,
        timeout=10,
    )
    assert details.returncode == 0, details.stderr
    assert f"Identifier={expected_id}\n" in details.stderr, details.stderr
    assert re.search(
        r"^CodeDirectory .*flags=.*\([^)]*\bruntime\b[^)]*\)", details.stderr, re.M
    ), f"Hardened Runtime missing on {target}:\n{details.stderr}"

    entitlements_proc = subprocess.run(
        ["/usr/bin/codesign", "-d", "--entitlements", "-", "--xml", str(target)],
        capture_output=True,
        timeout=10,
    )
    assert entitlements_proc.returncode == 0, entitlements_proc.stderr
    with entitlements_path.open("rb") as source:
        expected_entitlements = plistlib.load(source)
    actual_entitlements = (
        plistlib.loads(entitlements_proc.stdout)
        if entitlements_proc.stdout.strip()
        else {}
    )
    assert actual_entitlements == expected_entitlements, (
        target,
        actual_entitlements,
        expected_entitlements,
    )


def check_bundle(bundle, arch, smoke_tagger):
    host_arch = platform.machine()
    assert host_arch in ("arm64", "x86_64"), host_arch
    app_version = package_version("Cargo.toml")
    worker_version = package_version("crates/voxa-speech/Cargo.toml")
    assert app_version == worker_version, (app_version, worker_version)

    assert bundle.is_dir(), f"bundle not found: {bundle}"
    plist_path = bundle / "Contents/Info.plist"
    with plist_path.open("rb") as source:
        plist = plistlib.load(source)
    assert plist.get("CFBundleName") == "Voxa", plist
    assert plist.get("CFBundleIdentifier") == "sh.codework.voxa", plist
    assert plist.get("CFBundleExecutable") == "voxa", plist
    assert plist.get("CFBundlePackageType") == "APPL", plist
    assert plist.get("CFBundleShortVersionString") == app_version, plist
    assert int(plist.get("CFBundleVersion", "0")) > 0, plist
    for usage_key in (
        "NSMicrophoneUsageDescription",
        "NSAppleEventsUsageDescription",
        "NSAudioCaptureUsageDescription",
    ):
        assert str(plist.get(usage_key, "")).strip(), f"missing {usage_key}"

    app_exe = bundle / "Contents/MacOS/voxa"
    worker = bundle / "Contents/Helpers/voxa-speech"
    assert app_exe.is_file() and app_exe.stat().st_mode & 0o111, app_exe
    assert worker.is_file() and worker.stat().st_mode & 0o111, worker
    assert macho_archs(app_exe) == [arch], (app_exe, macho_archs(app_exe))
    assert macho_archs(worker) == [arch], (worker, macho_archs(worker))
    assert_system_dependencies(app_exe)
    assert_system_dependencies(worker)

    cleanup = bundle / "Contents/Resources/cleanup-v3"
    for relative in (
        "runtime.json",
        "tokenizer.json",
        "CleanupTaggerV3.mlmodelc/model.mil",
        "CleanupTaggerV3.mlmodelc/coremldata.bin",
        "CleanupTaggerV3.mlmodelc/weights/weight.bin",
        "licenses/Hex-MIT.txt",
    ):
        assert (cleanup / relative).is_file(), cleanup / relative

    with tempfile.TemporaryDirectory(prefix="voxa-package-") as temp:
        installed = pathlib.Path(temp) / "Applications" / "Voxa.app"
        installed.parent.mkdir(parents=True)
        shutil.copytree(bundle, installed, symlinks=True)
        installed_exe = installed / "Contents/MacOS/voxa"
        installed_worker = installed / "Contents/Helpers/voxa-speech"
        check_code_signature(
            installed_worker,
            "sh.codework.voxa.speech",
            root / "packaging/macos/voxa-speech.entitlements",
        )
        check_code_signature(
            installed,
            "sh.codework.voxa",
            root / "packaging/macos/Voxa.entitlements",
        )
        result = subprocess.run(
            command_for_arch([str(installed_exe), "--version"], arch, host_arch),
            capture_output=True,
            text=True,
            timeout=10,
        )
        assert (result.returncode, result.stdout, result.stderr) == (
            0,
            f"voxa {app_version}\n",
            "",
        ), result
        result = subprocess.run(
            command_for_arch([str(installed_worker), "--version"], arch, host_arch),
            capture_output=True,
            text=True,
            timeout=10,
        )
        assert (result.returncode, result.stdout, result.stderr) == (
            0,
            f"voxa-speech {worker_version}\n",
            "",
        ), result
        check_worker_handshake(installed_worker, arch, host_arch, app_version)

        if smoke_tagger:
            sample = "hello comma how are you question mark\n"
            result = subprocess.run(
                command_for_arch(
                    [str(installed_exe), "--test-tagger"], arch, host_arch
                ),
                input=sample,
                capture_output=True,
                text=True,
                timeout=120,
            )
            assert result.returncode == 0, result.stderr
            assert result.stdout.strip().lower() == "hello, how are you?", result.stdout

    print(f"packaging: ok ({arch})")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "bundle",
        nargs="?",
        default="target/debug/Voxa.app",
        help="path to the packaged Voxa.app",
    )
    parser.add_argument("--arch", choices=["arm64", "x86_64"])
    parser.add_argument(
        "--smoke-tagger",
        action="store_true",
        help="run the debug-only bundled cleanup tagger smoke check",
    )
    args = parser.parse_args()
    bundle = pathlib.Path(args.bundle)
    if not bundle.is_absolute():
        bundle = root / bundle
    arch = args.arch or infer_arch(bundle)
    try:
        check_bundle(bundle, arch, args.smoke_tagger)
    except RuntimeError as error:
        print(f"packaging: slice check passed; {error}", file=sys.stderr)
        return 0


if __name__ == "__main__":
    sys.exit(main())
