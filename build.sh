#!/bin/bash
set -eu
cd "$(dirname "$0")"
export PATH="$PWD/.tools/cmake/data/bin:$PATH"
# Share one local signing identity across profiles, even after cargo clean.
identity_file=.voxa-signing-identity
identity=${VOXA_SIGNING_IDENTITY:-}
if [[ -z "$identity" && -f "$identity_file" ]]; then
    identity=$(cat "$identity_file")
fi
if [[ -z "$identity" ]]; then
    echo "Choose a signing certificate with security find-identity -v -p codesigning." >&2
    echo "Save its 40-character hash in $identity_file or set VOXA_SIGNING_IDENTITY." >&2
    exit 1
fi
if [[ "$identity" != - && ! "$identity" =~ ^[[:xdigit:]]{40}$ ]]; then
    echo "Expected a 40-character signing certificate hash." >&2
    exit 1
fi

package_version() {
    sed -n 's/^version = "\(.*\)"$/\1/p' "$1" | head -n 1
}
app_version=$(package_version Cargo.toml)
worker_version=$(package_version crates/voxa-speech/Cargo.toml)
client_version=$(package_version crates/voxa-speech-client/Cargo.toml)
if [[ -z "$app_version" || "$app_version" != "$worker_version" || "$worker_version" != "$client_version" ]]; then
    echo "App, worker and client crate versions must match ($app_version, $worker_version, $client_version)." >&2
    exit 1
fi

root_args=("$@")
profile=debug
target=""
target_dir=target
target_dir_set=0
profile_name=""
release=0
locked=0
frozen=0
offline=0
i=0
while [[ $i -lt ${#root_args[@]} ]]; do
    arg=${root_args[$i]}
    case "$arg" in
        --release)
            release=1
            profile=release
            ;;
        --profile)
            i=$((i + 1))
            if [[ $i -ge ${#root_args[@]} ]]; then
                echo "--profile requires a value." >&2
                exit 1
            fi
            profile_name=${root_args[$i]}
            ;;
        --profile=*)
            profile_name=${arg#--profile=}
            ;;
        --target)
            i=$((i + 1))
            if [[ $i -ge ${#root_args[@]} ]]; then
                echo "--target requires a value." >&2
                exit 1
            fi
            target=${root_args[$i]}
            ;;
        --target=*)
            target=${arg#--target=}
            ;;
        --target-dir)
            i=$((i + 1))
            if [[ $i -ge ${#root_args[@]} ]]; then
                echo "--target-dir requires a value." >&2
                exit 1
            fi
            target_dir=${root_args[$i]}
            target_dir_set=1
            ;;
        --target-dir=*)
            target_dir=${arg#--target-dir=}
            target_dir_set=1
            ;;
        --locked)
            locked=1
            ;;
        --frozen)
            frozen=1
            ;;
        --offline)
            offline=1
            ;;
    esac
    i=$((i + 1))
done
if [[ -n "$profile_name" ]]; then
    case "$profile_name" in
        dev) profile=debug ;;
        release) profile=release ;;
        *) profile=$profile_name ;;
    esac
fi

if [[ -n "$target" ]]; then
    case "$target" in
        aarch64-apple-darwin) expected_arch=arm64 ;;
        x86_64-apple-darwin) expected_arch=x86_64 ;;
        *)
            echo "Unsupported macOS target: $target (use aarch64-apple-darwin or x86_64-apple-darwin)." >&2
            exit 1
            ;;
    esac
    artifact_dir="$target_dir/$target/$profile"
else
    case "$(uname -m)" in
        arm64) expected_arch=arm64 ;;
        x86_64) expected_arch=x86_64 ;;
        *)
            echo "build.sh requires macOS on Apple Silicon or Intel." >&2
            exit 1
            ;;
    esac
    artifact_dir="$target_dir/$profile"
fi

cargo build ${root_args[@]+"${root_args[@]}"}
if [[ ! -f "$artifact_dir/voxa" ]]; then
    echo "Expected desktop binary at $artifact_dir/voxa." >&2
    exit 1
fi

worker_args=()
if [[ $locked -eq 1 ]]; then worker_args+=(--locked); fi
if [[ $frozen -eq 1 ]]; then worker_args+=(--frozen); fi
if [[ $offline -eq 1 ]]; then worker_args+=(--offline); fi
if [[ $release -eq 1 ]]; then worker_args+=(--release); fi
if [[ -n "$profile_name" ]]; then worker_args+=(--profile "$profile_name"); fi
if [[ -n "$target" ]]; then worker_args+=(--target "$target"); fi
if [[ $target_dir_set -eq 1 ]]; then worker_args+=(--target-dir "$target_dir"); fi
cargo build ${worker_args[@]+"${worker_args[@]}"} -p voxa-speech --features parakeet-metal,whisper-metal
if [[ ! -f "$artifact_dir/voxa-speech" ]]; then
    echo "Expected speech worker at $artifact_dir/voxa-speech." >&2
    exit 1
fi

check_slice() {
    local binary=$1
    local archs
    archs=$(xcrun lipo -archs "$binary")
    if [[ "$archs" != "$expected_arch" ]]; then
        echo "Expected $binary to contain only $expected_arch, found: $archs." >&2
        exit 1
    fi
}

app_entitlements="packaging/macos/Voxa.entitlements"
worker_entitlements="packaging/macos/voxa-speech.entitlements"
if [[ ! -f "$app_entitlements" || ! -f "$worker_entitlements" ]]; then
    echo "Missing macOS entitlements plists under packaging/macos/." >&2
    exit 1
fi

is_developer_id_identity() {
    local hash=$1
    local identities
    identities=$(security find-identity -v -p codesigning 2>/dev/null || true)
    grep -i "$hash" <<<"$identities" | grep -q "Developer ID Application:"
}

sign_flags=(--force --options runtime)
if [[ "$identity" == - ]]; then
    sign_flags+=(--timestamp=none)
elif [[ "${VOXA_SIGN_TIMESTAMP:-}" == "1" ]]; then
    sign_flags+=(--timestamp)
elif [[ "${VOXA_SIGN_TIMESTAMP:-}" == "0" ]]; then
    sign_flags+=(--timestamp=none)
elif is_developer_id_identity "$identity"; then
    sign_flags+=(--timestamp)
fi

sign_item() {
    local target_path=$1
    shift
    codesign "${sign_flags[@]}" "$@" --sign "$identity" "$target_path"
}

app="$artifact_dir/Voxa.app"
# Sign separately so a locked keychain or expired certificate leaves the app intact.
mkdir -p "$artifact_dir"
stage=$(mktemp -d "$artifact_dir/.voxa.XXXXXX")
trap 'rm -rf "$stage"' EXIT
bundle="$stage/Voxa.app"
mkdir -p "$bundle/Contents/MacOS" "$bundle/Contents/Helpers"
cp Info.plist "$bundle/Contents/"
/usr/libexec/PlistBuddy -c "Set :CFBundleShortVersionString $app_version" "$bundle/Contents/Info.plist"
/usr/libexec/PlistBuddy -c "Set :CFBundleVersion $(date +%s)" "$bundle/Contents/Info.plist"
bash cleanup-model.sh "$bundle/Contents/Resources/cleanup-v3"
cp "$artifact_dir/voxa" "$bundle/Contents/MacOS/voxa"
cp "$artifact_dir/voxa-speech" "$bundle/Contents/Helpers/voxa-speech"
chmod 755 "$bundle/Contents/MacOS/voxa" "$bundle/Contents/Helpers/voxa-speech"
check_slice "$bundle/Contents/MacOS/voxa"
check_slice "$bundle/Contents/Helpers/voxa-speech"
# Sign inside-out: nested libraries/frameworks, then helpers, then the outer app bundle.
if [[ -d "$bundle/Contents/Frameworks" ]]; then
    while IFS= read -r -d '' nested_lib; do
        sign_item "$nested_lib"
    done < <(find "$bundle/Contents/Frameworks" -type f \( -name '*.dylib' -o -name '*.so' \) -print0 | sort -z)
    while IFS= read -r -d '' nested_fw; do
        sign_item "$nested_fw"
    done < <(find "$bundle/Contents/Frameworks" -depth -type d -name '*.framework' -print0)
fi
sign_item "$bundle/Contents/Helpers/voxa-speech" \
    --identifier "sh.codework.voxa.speech" \
    --entitlements "$worker_entitlements"
while IFS= read -r -d '' extra_helper; do
    if [[ "$extra_helper" != "$bundle/Contents/Helpers/voxa-speech" ]]; then
        sign_item "$extra_helper" --entitlements "$worker_entitlements"
    fi
done < <(find "$bundle/Contents/Helpers" -maxdepth 1 -type f -perm -111 -print0 | sort -z)
sign_item "$bundle" --entitlements "$app_entitlements"
codesign --verify --strict --verbose=2 "$bundle/Contents/Helpers/voxa-speech"
codesign --verify --deep --strict --verbose=2 "$bundle"
if [[ "$identity" == - ]]; then
    echo "Ad hoc signing can invalidate macOS privacy grants on rebuild." >&2
fi
if [[ -e "$app" ]]; then mv "$app" "$stage/previous.app"; fi
mv "$bundle" "$app"
echo "$PWD/$app"
