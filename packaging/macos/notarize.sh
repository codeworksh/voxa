#!/bin/bash
set -euo pipefail

usage() {
    cat <<'EOF'
Usage: packaging/macos/notarize.sh <path/to/Voxa.app> [options]

Notarize, staple, and Gatekeeper-validate a Developer ID-signed macOS Voxa.app bundle.

Options:
  --keychain-profile <name>  xcrun notarytool keychain profile (or set VOXA_NOTARY_PROFILE)
  --output-zip <path>        Keep the submission ZIP at this path instead of a temporary file
  --verify-only              Only verify signatures, stapled ticket, and Gatekeeper assessment
  --dry-run                  Run pre-flight and credential checks and print commands without submitting
  --allow-adhoc-preflight    Allow ad hoc signatures during --dry-run (for local testing only)
  -h, --help                 Show this help message

Alternative credentials (App Store Connect API key, never logged):
  VOXA_NOTARY_KEY_PATH       Path to the .p8 private key file
  VOXA_NOTARY_KEY_ID         App Store Connect API key ID
  VOXA_NOTARY_ISSUER_ID      App Store Connect issuer UUID
EOF
}

bundle=""
keychain_profile="${VOXA_NOTARY_PROFILE:-}"
output_zip=""
verify_only=0
dry_run=0
allow_adhoc_preflight=0

while [[ $# -gt 0 ]]; do
    case "$1" in
        --keychain-profile)
            shift
            if [[ $# -eq 0 ]]; then
                echo "--keychain-profile requires a value." >&2
                exit 1
            fi
            keychain_profile="$1"
            ;;
        --keychain-profile=*)
            keychain_profile="${1#--keychain-profile=}"
            ;;
        --output-zip)
            shift
            if [[ $# -eq 0 ]]; then
                echo "--output-zip requires a value." >&2
                exit 1
            fi
            output_zip="$1"
            ;;
        --output-zip=*)
            output_zip="${1#--output-zip=}"
            ;;
        --verify-only)
            verify_only=1
            ;;
        --dry-run)
            dry_run=1
            ;;
        --allow-adhoc-preflight)
            allow_adhoc_preflight=1
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        -*)
            echo "Unknown option: $1" >&2
            usage >&2
            exit 1
            ;;
        *)
            if [[ -n "$bundle" ]]; then
                echo "Unexpected extra argument: $1" >&2
                exit 1
            fi
            bundle="$1"
            ;;
    esac
    shift
done

if [[ -z "$bundle" ]]; then
    echo "Missing path to Voxa.app." >&2
    usage >&2
    exit 1
fi

if [[ $allow_adhoc_preflight -eq 1 && $dry_run -eq 0 ]]; then
    echo "--allow-adhoc-preflight may only be used with --dry-run." >&2
    exit 1
fi

if [[ ! -d "$bundle" || "${bundle%.app}" == "$bundle" ]]; then
    echo "Expected an existing .app bundle: $bundle" >&2
    exit 1
fi

info_plist="$bundle/Contents/Info.plist"
app_bin="$bundle/Contents/MacOS/voxa"
worker_bin="$bundle/Contents/Helpers/voxa-speech"
for required in "$info_plist" "$app_bin" "$worker_bin"; do
    if [[ ! -f "$required" ]]; then
        echo "Incomplete bundle; missing $required" >&2
        exit 1
    fi
done

forbidden_entitlements=(
    "com.apple.security.get-task-allow"
    "com.apple.security.cs.allow-jit"
    "com.apple.security.cs.allow-unsigned-executable-memory"
    "com.apple.security.cs.disable-library-validation"
    "com.apple.security.cs.allow-dyld-environment-variables"
    "com.apple.security.cs.debugger"
)

check_entitlements() {
    local target=$1
    local xml
    xml=$(codesign -d --entitlements - --xml "$target" 2>/dev/null || true)
    for key in "${forbidden_entitlements[@]}"; do
        if grep -q "<key>${key}</key>" <<<"$xml"; then
            echo "Forbidden entitlement '$key' found on $target." >&2
            exit 1
        fi
    done
}

check_signature_metadata() {
    local target=$1
    local expected_id=$2
    local details
    details=$(codesign -dvv "$target" 2>&1)

    if ! grep -q "^Identifier=${expected_id}$" <<<"$details"; then
        echo "Expected signing Identifier=${expected_id} on $target." >&2
        exit 1
    fi
    if ! grep -Eq "^CodeDirectory .*flags=[^ ]*(\(|,)runtime(,|\))" <<<"$details"; then
        echo "Hardened Runtime is not enabled on $target." >&2
        exit 1
    fi

    if [[ $allow_adhoc_preflight -eq 0 ]]; then
        if grep -q "^Signature=adhoc$" <<<"$details"; then
            echo "Cannot notarize an ad hoc signed binary: $target (sign with a Developer ID Application certificate)." >&2
            exit 1
        fi
        if ! grep -q "^Authority=Developer ID Application:" <<<"$details"; then
            echo "Expected a Developer ID Application signing authority on $target." >&2
            exit 1
        fi
        if ! grep -q "^Timestamp=" <<<"$details" || grep -q "^Timestamp=none$" <<<"$details"; then
            echo "Expected a secure timestamp on $target (codesign --timestamp)." >&2
            exit 1
        fi
    fi

    check_entitlements "$target"
}

# Pre-flight: verify inside-out signatures, hardened runtime, authority, timestamp, and entitlements.
codesign --verify --strict --verbose=2 "$worker_bin"
codesign --verify --deep --strict --verbose=2 "$bundle"
check_signature_metadata "$worker_bin" "sh.codework.voxa.speech"
check_signature_metadata "$bundle" "sh.codework.voxa"

if [[ $verify_only -eq 1 ]]; then
    xcrun stapler validate "$bundle"
    spctl --assess --type exec --verbose=4 "$bundle"
    echo "Verified notarization and Gatekeeper acceptance for $bundle"
    exit 0
fi

# Resolve notarization credentials (fail closed; never echo secrets).
notary_args=()
notary_display=()
if [[ -n "$keychain_profile" ]]; then
    notary_args=(--keychain-profile "$keychain_profile")
    notary_display=(--keychain-profile "$keychain_profile")
elif [[ -n "${VOXA_NOTARY_KEY_PATH:-}" || -n "${VOXA_NOTARY_KEY_ID:-}" || -n "${VOXA_NOTARY_ISSUER_ID:-}" ]]; then
    if [[ -z "${VOXA_NOTARY_KEY_PATH:-}" || -z "${VOXA_NOTARY_KEY_ID:-}" || -z "${VOXA_NOTARY_ISSUER_ID:-}" ]]; then
        echo "Incomplete App Store Connect API key credentials: set VOXA_NOTARY_KEY_PATH, VOXA_NOTARY_KEY_ID, and VOXA_NOTARY_ISSUER_ID." >&2
        exit 1
    fi
    if [[ ! -r "${VOXA_NOTARY_KEY_PATH}" ]]; then
        echo "VOXA_NOTARY_KEY_PATH does not point to a readable file." >&2
        exit 1
    fi
    notary_args=(--key "${VOXA_NOTARY_KEY_PATH}" --key-id "${VOXA_NOTARY_KEY_ID}" --issuer "${VOXA_NOTARY_ISSUER_ID}")
    notary_display=(--key "<redacted>" --key-id "<redacted>" --issuer "<redacted>")
else
    echo "Missing notarization credentials." >&2
    echo "Pass --keychain-profile <name> (or set VOXA_NOTARY_PROFILE), or set VOXA_NOTARY_KEY_PATH, VOXA_NOTARY_KEY_ID, and VOXA_NOTARY_ISSUER_ID." >&2
    exit 1
fi

temp_dir=""
cleanup() {
    if [[ -n "$temp_dir" && -d "$temp_dir" ]]; then
        rm -rf "$temp_dir"
    fi
}
trap cleanup EXIT

if [[ -n "$output_zip" ]]; then
    zip_path="$output_zip"
else
    temp_dir=$(mktemp -d "${TMPDIR:-/tmp}/voxa-notarize.XXXXXX")
    zip_path="$temp_dir/Voxa.zip"
fi

if [[ $dry_run -eq 1 ]]; then
    echo "[dry-run] Pre-flight signature and credential checks passed for $bundle"
    echo "[dry-run] ditto -c -k --keepParent $bundle $zip_path"
    echo "[dry-run] xcrun notarytool submit $zip_path ${notary_display[*]} --wait"
    echo "[dry-run] xcrun stapler staple $bundle"
    echo "[dry-run] xcrun stapler validate $bundle"
    echo "[dry-run] spctl --assess --type exec --verbose=4 $bundle"
    exit 0
fi

mkdir -p "$(dirname "$zip_path")"
rm -f "$zip_path"
ditto -c -k --keepParent "$bundle" "$zip_path"

if ! xcrun notarytool submit "$zip_path" "${notary_args[@]}" --wait; then
    echo "Notarization failed. Inspect the submission log with: xcrun notarytool log <submission-id> --keychain-profile <profile>" >&2
    exit 1
fi

xcrun stapler staple "$bundle"
xcrun stapler validate "$bundle"
spctl --assess --type exec --verbose=4 "$bundle"
echo "Notarized, stapled, and Gatekeeper-verified: $bundle"
