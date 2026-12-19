#!/bin/sh
set -eu

usage() {
    cat <<'EOF'
Usage: uninstall.sh [--prefix DIR]

Remove Voxa files previously installed into DIR (default: ${HOME}/.local).
User configuration, history, and downloaded speech models are never removed.
EOF
}

prefix="${HOME:-}/.local"
while [ $# -gt 0 ]; do
    case "$1" in
        --prefix)
            if [ $# -lt 2 ]; then
                echo "uninstall.sh: --prefix requires a directory argument" >&2
                exit 2
            fi
            prefix="$2"
            shift 2
            ;;
        --prefix=*)
            prefix="${1#--prefix=}"
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "uninstall.sh: unknown argument: $1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

if [ -z "$prefix" ]; then
    echo "uninstall.sh: prefix must not be empty" >&2
    exit 2
fi

case "$prefix" in
    /*) ;;
    *)
        echo "uninstall.sh: prefix must be an absolute path: $prefix" >&2
        exit 2
        ;;
esac

if printf '%s' "$prefix" | LC_ALL=C grep -q '[[:cntrl:]]'; then
    echo "uninstall.sh: prefix must not contain control characters" >&2
    exit 2
fi

while [ "$prefix" != "/" ] && [ "${prefix%/}" != "$prefix" ]; do
    prefix="${prefix%/}"
done

remove_rel() {
    rel="$1"
    case "$rel" in
        ""|/*|*../*|*/..|..)
            return 0
            ;;
    esac
    target="$prefix/$rel"
    if [ -f "$target" ] || [ -L "$target" ]; then
        rm -f "$target"
    fi
}

manifest="$prefix/share/voxa/install-manifest.txt"
if [ -f "$manifest" ]; then
    while IFS= read -r rel; do
        remove_rel "$rel"
    done < "$manifest"
    rm -f "$manifest"
else
    for rel in \
        "bin/voxa" \
        "libexec/voxa/voxa-speech" \
        "share/applications/sh.codework.voxa.desktop" \
        "share/metainfo/sh.codework.voxa.metainfo.xml" \
        "share/icons/hicolor/scalable/apps/sh.codework.voxa.svg" \
        "share/doc/voxa/LICENSE" \
        "share/doc/voxa/linux-packaging.md"; do
        remove_rel "$rel"
    done
fi

# Remove empty directories created for Voxa without disturbing unrelated files
# or user data (such as downloaded speech models).
for rel_dir in \
    "libexec/voxa" \
    "libexec" \
    "bin" \
    "share/doc/voxa" \
    "share/doc" \
    "share/voxa" \
    "share/applications" \
    "share/metainfo" \
    "share/icons/hicolor/scalable/apps" \
    "share/icons/hicolor/scalable" \
    "share/icons/hicolor" \
    "share/icons" \
    "share"; do
    dir="$prefix/$rel_dir"
    if [ -d "$dir" ]; then
        rmdir "$dir" 2>/dev/null || true
    fi
done

if [ -d "$prefix/share/applications" ] && command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database -q "$prefix/share/applications" 2>/dev/null || true
fi
if [ -d "$prefix/share/icons/hicolor" ] && command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -q -t -f "$prefix/share/icons/hicolor" 2>/dev/null || true
fi

printf 'Uninstalled Voxa from %s\n' "$prefix"
