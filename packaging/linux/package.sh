#!/bin/sh
set -eu

# Reproducible Linux packaging entrypoint for Voxa.
#
# By default, expects prebuilt Linux desktop (`--app-bin`) and speech worker
# (`--worker-bin`) binaries, or builds `voxa-speech` on a Linux host when
# `--build-worker` is passed. Delegates deterministic staging, checksums, and
# tarball/AppDir generation to packaging/linux/package.py.

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
repo_root=$(CDPATH= cd -- "$script_dir/../.." && pwd)

usage() {
    cat <<'EOF'
Usage: packaging/linux/package.sh [OPTIONS]

Options:
  --app-bin PATH          Path to the compiled Linux voxa desktop executable (required)
  --worker-bin PATH       Path to the compiled Linux voxa-speech binary
  --build-worker          Build voxa-speech with Cargo on this Linux host
  --worker-features LIST  Cargo features for --build-worker (e.g. parakeet,whisper)
  --target TRIPLE         Cargo target triple (x86_64-unknown-linux-gnu or aarch64-unknown-linux-gnu)
  --arch ARCH             Target architecture: x86_64 or aarch64 (default: inferred)
  --output-dir DIR        Output directory (default: target/linux-package)
  --appdir                Also generate a Voxa-<version>-<arch>.AppDir tree
  --profile PROFILE       Cargo profile for --build-worker (default: release)
  -h, --help              Show this help message
EOF
}

app_bin=""
worker_bin=""
build_worker=0
worker_features=""
target=""
arch=""
output_dir="$repo_root/target/linux-package"
appdir=0
profile="release"

while [ $# -gt 0 ]; do
    case "$1" in
        --app-bin)
            app_bin="$2"
            shift 2
            ;;
        --app-bin=*)
            app_bin="${1#--app-bin=}"
            shift
            ;;
        --worker-bin)
            worker_bin="$2"
            shift 2
            ;;
        --worker-bin=*)
            worker_bin="${1#--worker-bin=}"
            shift
            ;;
        --build-worker)
            build_worker=1
            shift
            ;;
        --worker-features)
            worker_features="$2"
            shift 2
            ;;
        --worker-features=*)
            worker_features="${1#--worker-features=}"
            shift
            ;;
        --target)
            target="$2"
            shift 2
            ;;
        --target=*)
            target="${1#--target=}"
            shift
            ;;
        --arch)
            arch="$2"
            shift 2
            ;;
        --arch=*)
            arch="${1#--arch=}"
            shift
            ;;
        --output-dir)
            output_dir="$2"
            shift 2
            ;;
        --output-dir=*)
            output_dir="${1#--output-dir=}"
            shift
            ;;
        --profile)
            profile="$2"
            shift 2
            ;;
        --profile=*)
            profile="${1#--profile=}"
            shift
            ;;
        --appdir)
            appdir=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "package.sh: unknown argument: $1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

if [ -z "$arch" ]; then
    case "$target" in
        x86_64-unknown-linux-*) arch="x86_64" ;;
        aarch64-unknown-linux-*) arch="aarch64" ;;
        "")
            case "$(uname -m)" in
                x86_64|amd64) arch="x86_64" ;;
                aarch64|arm64) arch="aarch64" ;;
                *)
                    echo "package.sh: unsupported architecture; pass --arch x86_64 or --arch aarch64" >&2
                    exit 2
                    ;;
            esac
            ;;
        *)
            echo "package.sh: unsupported Linux target triple: $target" >&2
            exit 2
            ;;
    esac
fi

if [ "$build_worker" -eq 1 ]; then
    set -- cargo build --locked -p voxa-speech
    if [ "$profile" = "release" ]; then
        set -- "$@" --release
    elif [ "$profile" != "debug" ] && [ "$profile" != "dev" ]; then
        set -- "$@" --profile "$profile"
    fi
    if [ -n "$target" ]; then
        set -- "$@" --target "$target"
    fi
    if [ -n "$worker_features" ]; then
        set -- "$@" --features "$worker_features"
    fi
    (cd "$repo_root" && "$@")
    if [ -n "$target" ]; then
        worker_bin="$repo_root/target/$target/$profile/voxa-speech"
    else
        worker_bin="$repo_root/target/$profile/voxa-speech"
    fi
fi

if [ -z "$app_bin" ] || [ -z "$worker_bin" ]; then
    echo "package.sh: both --app-bin and --worker-bin (or --build-worker) are required" >&2
    usage >&2
    exit 2
fi

set -- python3 "$script_dir/package.py" \
    --app-bin "$app_bin" \
    --worker-bin "$worker_bin" \
    --arch "$arch" \
    --output-dir "$output_dir"
if [ "$appdir" -eq 1 ]; then
    set -- "$@" --appdir
fi

exec "$@"
