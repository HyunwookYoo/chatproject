#!/usr/bin/env bash
# Puts an `unzip` on PATH for subosito/flutter-action on a Windows runner whose image has none
# (windows-2025-vs2026 20261207). The action only calls `unzip -q -o ARCHIVE -d DEST`, and the
# tar that ships with Windows reads zip.
set -euo pipefail

if command -v unzip >/dev/null; then
	exit 0
fi

dir="$RUNNER_TEMP/unzip-shim"
mkdir -p "$dir"
cat >"$dir/unzip" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
if [ "$#" -ne 5 ] || [ "$1" != -q ] || [ "$2" != -o ] || [ "$4" != -d ]; then
	echo "unzip shim: only 'unzip -q -o ARCHIVE -d DEST' is supported" >&2
	exit 2
fi
mkdir -p "$5"
"$(cygpath -u "$SYSTEMROOT")/System32/tar.exe" -xf "$(cygpath -w "$3")" -C "$(cygpath -w "$5")"
EOF
chmod +x "$dir/unzip"
cygpath -w "$dir" >>"$GITHUB_PATH"
