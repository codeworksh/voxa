"""Verify macOS entitlements, Info.plist metadata, bundle signing, and notarization workflow.

Static plist checks and mock-toolchain notarization checks run without Apple Developer
credentials. When a built Voxa.app bundle is supplied (or present at target/debug/Voxa.app),
live codesign verification, embedded entitlements, Hardened Runtime flags, and designated
requirement checks are also executed against the bundle.
"""
import argparse
import os
import pathlib
import plistlib
import re
import stat
import subprocess
import sys
import tempfile

root = pathlib.Path(__file__).resolve().parents[1]
APP_ENTITLEMENTS = root / "packaging/macos/Voxa.entitlements"
WORKER_ENTITLEMENTS = root / "packaging/macos/voxa-speech.entitlements"
INFO_PLIST = root / "Info.plist"
NOTARIZE_SCRIPT = root / "packaging/macos/notarize.sh"

EXPECTED_APP_ENTITLEMENTS = {
    "com.apple.security.device.audio-input": True,
    "com.apple.security.automation.apple-events": True,
}
EXPECTED_WORKER_ENTITLEMENTS = {}

FORBIDDEN_ENTITLEMENTS = {
    "com.apple.security.get-task-allow",
    "com.apple.security.cs.allow-jit",
    "com.apple.security.cs.allow-unsigned-executable-memory",
    "com.apple.security.cs.disable-library-validation",
    "com.apple.security.cs.allow-dyld-environment-variables",
    "com.apple.security.cs.debugger",
    "com.apple.security.device.camera",
    "com.apple.security.personal-information.addressbook",
    "com.apple.security.personal-information.calendars",
    "com.apple.security.personal-information.location",
    "com.apple.security.personal-information.photos-library",
}


def load_plist(path):
    with path.open("rb") as source:
        return plistlib.load(source)


def check_entitlement_plists():
    app_ent = load_plist(APP_ENTITLEMENTS)
    worker_ent = load_plist(WORKER_ENTITLEMENTS)
    assert app_ent == EXPECTED_APP_ENTITLEMENTS, (app_ent, EXPECTED_APP_ENTITLEMENTS)
    assert worker_ent == EXPECTED_WORKER_ENTITLEMENTS, (
        worker_ent,
        EXPECTED_WORKER_ENTITLEMENTS,
    )
    for name, data in (("Voxa", app_ent), ("voxa-speech", worker_ent)):
        overlap = FORBIDDEN_ENTITLEMENTS.intersection(data.keys())
        assert not overlap, f"forbidden entitlements in {name}: {sorted(overlap)}"
        for key, value in data.items():
            assert isinstance(value, bool), f"non-boolean entitlement {key}: {value!r}"


def check_info_plist():
    plist = load_plist(INFO_PLIST)
    assert plist.get("CFBundleName") == "Voxa", plist
    assert plist.get("CFBundleIdentifier") == "sh.codework.voxa", plist
    assert plist.get("CFBundleExecutable") == "voxa", plist
    assert plist.get("CFBundlePackageType") == "APPL", plist
    assert plist.get("CFBundleInfoDictionaryVersion") == "6.0", plist
    for key in (
        "NSMicrophoneUsageDescription",
        "NSAppleEventsUsageDescription",
        "NSAudioCaptureUsageDescription",
    ):
        value = str(plist.get(key, "")).strip()
        assert value, f"missing or empty {key} in Info.plist"


def read_embedded_entitlements(target):
    result = subprocess.run(
        ["/usr/bin/codesign", "-d", "--entitlements", "-", "--xml", str(target)],
        capture_output=True,
        timeout=10,
    )
    assert result.returncode == 0, result.stderr
    if not result.stdout.strip():
        return {}
    return plistlib.loads(result.stdout)


def check_signed_bundle(bundle):
    assert bundle.is_dir(), f"bundle not found: {bundle}"
    worker = bundle / "Contents/Helpers/voxa-speech"
    assert worker.is_file(), f"worker not found: {worker}"

    for target, expected_id, expected_ent in (
        (worker, "sh.codework.voxa.speech", EXPECTED_WORKER_ENTITLEMENTS),
        (bundle, "sh.codework.voxa", EXPECTED_APP_ENTITLEMENTS),
    ):
        verify = subprocess.run(
            [
                "/usr/bin/codesign",
                "--verify",
                "--deep",
                "--strict",
                "--verbose=2",
                str(target),
            ],
            capture_output=True,
            text=True,
            timeout=30,
        )
        assert verify.returncode == 0, f"codesign verify failed for {target}:\n{verify.stderr}"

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

        actual_ent = read_embedded_entitlements(target)
        assert actual_ent == expected_ent, (target, actual_ent, expected_ent)

    # Designated requirement: certificate-signed bundles anchor to CFBundleIdentifier for
    # upgrade TCC continuity; ad hoc bundles bind to the binary's cdhash.
    bundle_details = subprocess.run(
        ["/usr/bin/codesign", "-dvv", str(bundle)],
        capture_output=True,
        text=True,
        timeout=10,
    )
    assert bundle_details.returncode == 0, bundle_details.stderr
    req = subprocess.run(
        ["/usr/bin/codesign", "-d", "-r-", str(bundle)],
        capture_output=True,
        text=True,
        timeout=10,
    )
    assert req.returncode == 0, req.stderr
    if "Signature=adhoc\n" in bundle_details.stderr:
        assert 'designated => cdhash H"' in req.stdout, req.stdout
    else:
        assert 'identifier "sh.codework.voxa"' in req.stdout, req.stdout


def run_notarize(args, env=None):
    merged_env = dict(os.environ)
    for var in (
        "VOXA_NOTARY_PROFILE",
        "VOXA_NOTARY_KEY_PATH",
        "VOXA_NOTARY_KEY_ID",
        "VOXA_NOTARY_ISSUER_ID",
    ):
        merged_env.pop(var, None)
    if env:
        merged_env.update(env)
    return subprocess.run(
        ["/bin/bash", str(NOTARIZE_SCRIPT), *args],
        capture_output=True,
        text=True,
        env=merged_env,
        timeout=30,
    )


def check_notarize_dry_run_on_bundle(bundle):
    # Fail closed when credentials are missing.
    res = run_notarize([str(bundle), "--dry-run", "--allow-adhoc-preflight"])
    assert res.returncode != 0, res
    assert "Missing notarization credentials" in res.stderr, res.stderr

    # Fail closed when --allow-adhoc-preflight is used without --dry-run.
    res = run_notarize(
        [str(bundle), "--keychain-profile", "dummy", "--allow-adhoc-preflight"]
    )
    assert res.returncode != 0, res
    assert "--allow-adhoc-preflight may only be used with --dry-run" in res.stderr, res.stderr

    # Fail closed on ad hoc bundle without --allow-adhoc-preflight.
    details = subprocess.run(
        ["/usr/bin/codesign", "-dvv", str(bundle)],
        capture_output=True,
        text=True,
        timeout=10,
    )
    if "Signature=adhoc" in details.stderr:
        res = run_notarize([str(bundle), "--keychain-profile", "dummy", "--dry-run"])
        assert res.returncode != 0, res
        assert "Cannot notarize an ad hoc signed binary" in res.stderr, res.stderr

    # Dry run with keychain profile succeeds and prints the expected pipeline.
    res = run_notarize(
        [
            str(bundle),
            "--keychain-profile",
            "voxa-notary-test",
            "--dry-run",
            "--allow-adhoc-preflight",
        ]
    )
    assert res.returncode == 0, res.stderr
    for expected in (
        "ditto -c -k --keepParent",
        "xcrun notarytool submit",
        "--keychain-profile voxa-notary-test --wait",
        "xcrun stapler staple",
        "xcrun stapler validate",
        "spctl --assess --type exec --verbose=4",
    ):
        assert expected in res.stdout, (expected, res.stdout)

    # Dry run with API key credentials redacts secret values from output.
    with tempfile.NamedTemporaryFile(prefix="voxa-key-", suffix=".p8") as key_file:
        secret_key_id = "SECRETKEYID1"
        secret_issuer = "11111111-2222-3333-4444-555555555555"
        res = run_notarize(
            [str(bundle), "--dry-run", "--allow-adhoc-preflight"],
            env={
                "VOXA_NOTARY_KEY_PATH": key_file.name,
                "VOXA_NOTARY_KEY_ID": secret_key_id,
                "VOXA_NOTARY_ISSUER_ID": secret_issuer,
            },
        )
        assert res.returncode == 0, res.stderr
        assert key_file.name not in res.stdout and key_file.name not in res.stderr, res
        assert secret_key_id not in res.stdout and secret_key_id not in res.stderr, res
        assert secret_issuer not in res.stdout and secret_issuer not in res.stderr, res
        assert "--key <redacted> --key-id <redacted> --issuer <redacted>" in res.stdout, res.stdout


def write_executable(path, content):
    path.write_text(content)
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


def check_notarize_mock_workflow():
    with tempfile.TemporaryDirectory(prefix="voxa-notarize-mock-") as temp:
        tmp = pathlib.Path(temp)
        mock_bin = tmp / "bin"
        mock_bin.mkdir()
        log_file = tmp / "calls.log"
        bundle = tmp / "Voxa.app"
        (bundle / "Contents/MacOS").mkdir(parents=True)
        (bundle / "Contents/Helpers").mkdir(parents=True)
        (bundle / "Contents/Info.plist").write_text("<plist/>")
        (bundle / "Contents/MacOS/voxa").write_text("")
        (bundle / "Contents/Helpers/voxa-speech").write_text("")

        write_executable(
            mock_bin / "codesign",
            f"""#!/bin/bash
set -eu
echo "codesign $*" >> "{log_file}"
if [[ "$1" == "--verify" ]]; then
    exit 0
fi
if [[ "$1" == "-dvv" ]]; then
    target="${{@: -1}}"
    if [[ "$target" == *voxa-speech ]]; then
        echo "Identifier=sh.codework.voxa.speech" >&2
    else
        echo "Identifier=sh.codework.voxa" >&2
    fi
    echo "CodeDirectory v=20500 size=100 flags=0x10000(runtime) hashes=1+7" >&2
    echo "Authority=Developer ID Application: Codework (TEAM123456)" >&2
    echo "Timestamp=Jan 1, 2026 at 12:00:00 PM" >&2
    exit 0
fi
if [[ "$1" == "-d" && "$2" == "--entitlements" ]]; then
    if [[ "${{MOCK_BAD_ENTITLEMENT:-0}}" == "1" ]]; then
        echo "<plist><dict><key>com.apple.security.get-task-allow</key><true/></dict></plist>"
    else
        echo "<plist><dict><key>com.apple.security.device.audio-input</key><true/></dict></plist>"
    fi
    exit 0
fi
exit 1
""",
        )
        write_executable(
            mock_bin / "ditto",
            f"""#!/bin/bash
set -eu
echo "ditto $*" >> "{log_file}"
touch "${{@: -1}}"
""",
        )
        write_executable(
            mock_bin / "xcrun",
            f"""#!/bin/bash
set -eu
echo "xcrun $*" >> "{log_file}"
if [[ "$1" == "notarytool" && "${{MOCK_NOTARY_FAIL:-0}}" == "1" ]]; then
    exit 1
fi
exit 0
""",
        )
        write_executable(
            mock_bin / "spctl",
            f"""#!/bin/bash
set -eu
echo "spctl $*" >> "{log_file}"
if [[ "${{MOCK_SPCTL_FAIL:-0}}" == "1" ]]; then
    echo "rejected" >&2
    exit 3
fi
echo "accepted"
""",
        )

        mock_env = {"PATH": f"{mock_bin}:{os.environ['PATH']}"}

        # Happy path: full submit + staple + validate + Gatekeeper assess.
        res = run_notarize(
            [str(bundle), "--keychain-profile", "release-profile"], env=mock_env
        )
        assert res.returncode == 0, res.stderr
        calls = log_file.read_text().splitlines()
        assert any(c.startswith("ditto -c -k --keepParent") for c in calls), calls
        assert any(
            "xcrun notarytool submit" in c and "--keychain-profile release-profile --wait" in c
            for c in calls
        ), calls
        assert any(c.startswith("xcrun stapler staple") for c in calls), calls
        assert any(c.startswith("xcrun stapler validate") for c in calls), calls
        assert any(
            c.startswith("spctl --assess --type exec --verbose=4") for c in calls
        ), calls

        # Verify-only path: does not call ditto or notarytool submit.
        log_file.write_text("")
        res = run_notarize([str(bundle), "--verify-only"], env=mock_env)
        assert res.returncode == 0, res.stderr
        calls = log_file.read_text().splitlines()
        assert not any("notarytool" in c for c in calls), calls
        assert any(c.startswith("xcrun stapler validate") for c in calls), calls
        assert any(
            c.startswith("spctl --assess --type exec --verbose=4") for c in calls
        ), calls

        # Forbidden entitlement blocks submission before ditto/notarytool.
        log_file.write_text("")
        res = run_notarize(
            [str(bundle), "--keychain-profile", "release-profile"],
            env={**mock_env, "MOCK_BAD_ENTITLEMENT": "1"},
        )
        assert res.returncode != 0, res
        assert "Forbidden entitlement" in res.stderr, res.stderr
        calls = log_file.read_text().splitlines()
        assert not any("notarytool" in c for c in calls), calls

        # Gatekeeper failure causes non-zero exit.
        res = run_notarize(
            [str(bundle), "--keychain-profile", "release-profile"],
            env={**mock_env, "MOCK_SPCTL_FAIL": "1"},
        )
        assert res.returncode != 0, res


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "bundle",
        nargs="?",
        default=None,
        help="optional path to a built Voxa.app bundle (defaults to target/debug/Voxa.app if present)",
    )
    parser.add_argument(
        "--require-bundle",
        action="store_true",
        help="fail if the bundle path does not exist",
    )
    args = parser.parse_args()

    check_entitlement_plists()
    check_info_plist()
    check_notarize_mock_workflow()

    bundle_path = (
        pathlib.Path(args.bundle)
        if args.bundle
        else root / "target/debug/Voxa.app"
    )
    if not bundle_path.is_absolute():
        bundle_path = root / bundle_path

    if bundle_path.is_dir():
        check_signed_bundle(bundle_path)
        check_notarize_dry_run_on_bundle(bundle_path)
        print(f"macos_signing: ok (static + mock + bundle {bundle_path})")
    else:
        if args.require_bundle:
            raise AssertionError(f"bundle not found: {bundle_path}")
        print("macos_signing: ok (static + mock; no built bundle inspected)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
