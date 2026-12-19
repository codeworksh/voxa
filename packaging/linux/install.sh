#!/bin/sh
set -eu

usage() {
    cat <<'EOF'
Usage: install.sh [--prefix DIR]

Install Voxa into DIR (default: ${HOME}/.local).
  - Desktop binary:  DIR/bin/voxa
  - Speech worker:   DIR/libexec/voxa/voxa-speech
  - Desktop entry:   DIR/share/applications/sh.codework.voxa.desktop
  - AppStream XML:   DIR/share/metainfo/sh.codework.voxa.metainfo.xml
  - Application icon: DIR/share/icons/hicolor/scalable/apps/sh.codework.voxa.svg
EOF
}

prefix="${HOME:-}/.local"
while [ $# -gt 0 ]; do
    case "$1" in
        --prefix)
            if [ $# -lt 2 ]; then
                echo "install.sh: --prefix requires a directory argument" >&2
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
            echo "install.sh: unknown argument: $1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

if [ -z "$prefix" ]; then
    echo "install.sh: prefix must not be empty" >&2
    exit 2
fi

case "$prefix" in
    /*) ;;
    *)
        echo "install.sh: prefix must be an absolute path: $prefix" >&2
        exit 2
        ;;
esac

# Reject ASCII control characters (including CR, LF, TAB) so the rendered
# desktop entry can never suffer key injection.
if printf '%s' "$prefix" | LC_ALL=C grep -q '[[:cntrl:]]'; then
    echo "install.sh: prefix must not contain control characters" >&2
    exit 2
fi

# Strip trailing slashes (except root "/").
while [ "$prefix" != "/" ] && [ "${prefix%/}" != "$prefix" ]; do
    prefix="${prefix%/}"
done

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)

for required in \
    "bin/voxa" \
    "libexec/voxa/voxa-speech" \
    "share/applications/sh.codework.voxa.desktop" \
    "share/metainfo/sh.codework.voxa.metainfo.xml" \
    "share/icons/hicolor/scalable/apps/sh.codework.voxa.svg" \
    "share/doc/voxa/LICENSE"; do
    if [ ! -f "$script_dir/$required" ]; then
        echo "install.sh: missing packaged file: $required" >&2
        exit 1
    fi
done

install_file() {
    mode="$1"
    src="$2"
    rel="$3"
    dest="$prefix/$rel"
    mkdir -p "$(dirname -- "$dest")"
    cp "$src" "$dest"
    chmod "$mode" "$dest"
}

install_file 0755 "$script_dir/bin/voxa" "bin/voxa"
install_file 0755 "$script_dir/libexec/voxa/voxa-speech" "libexec/voxa/voxa-speech"
install_file 0644 "$script_dir/share/metainfo/sh.codework.voxa.metainfo.xml" \
    "share/metainfo/sh.codework.voxa.metainfo.xml"
install_file 0644 "$script_dir/share/icons/hicolor/scalable/apps/sh.codework.voxa.svg" \
    "share/icons/hicolor/scalable/apps/sh.codework.voxa.svg"
install_file 0644 "$script_dir/share/doc/voxa/LICENSE" "share/doc/voxa/LICENSE"
if [ -f "$script_dir/share/doc/voxa/linux-packaging.md" ]; then
    install_file 0644 "$script_dir/share/doc/voxa/linux-packaging.md" \
        "share/doc/voxa/linux-packaging.md"
fi

# Render desktop entry with an escaped absolute Exec path so launching from
# desktop menus works even when <prefix>/bin is not on the session PATH.
exec_path="${prefix}/bin/voxa"
escaped_exec=$(printf '%s' "$exec_path" | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g' -e 's/\$/\\$/g' -e 's/`/\\`/g')

desktop_dest="$prefix/share/applications/sh.codework.voxa.desktop"
mkdir -p "$(dirname -- "$desktop_dest")"
awk -v exec_val="\"$escaped_exec\"" -v try_val="$exec_path" '
    /^Exec=/ { print "Exec=" exec_val; next }
    /^TryExec=/ { print "TryExec=" try_val; next }
    { print }
' "$script_dir/share/applications/sh.codework.voxa.desktop" > "$desktop_dest.tmp"
chmod 0644 "$desktop_dest.tmp"
mv "$desktop_dest.tmp" "$desktop_dest"

manifest="$prefix/share/voxa/install-manifest.txt"
mkdir -p "$(dirname -- "$manifest")"
{
    printf '%s\n' "bin/voxa"
    printf '%s\n' "libexec/voxa/voxa-speech"
    printf '%s\n' "share/applications/sh.codework.voxa.desktop"
    printf '%s\n' "share/metainfo/sh.codework.voxa.metainfo.xml"
    printf '%s\n' "share/icons/hicolor/scalable/apps/sh.codework.voxa.svg"
    printf '%s\n' "share/doc/voxa/LICENSE"
    if [ -f "$prefix/share/doc/voxa/linux-packaging.md" ]; then
        printf '%s\n' "share/doc/voxa/linux-packaging.md"
    fi
} > "$manifest.tmp"
chmod 0644 "$manifest.tmp"
mv "$manifest.tmp" "$manifest"

if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database -q "$prefix/share/applications" 2>/dev/null || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -q -t -f "$prefix/share/icons/hicolor" 2>/dev/null || true
fi

printf 'Installed Voxa into %s\n' "$prefix"
